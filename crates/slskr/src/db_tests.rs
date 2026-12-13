use super::Database;
use rusqlite::types::FromSql;
use std::path::Path;

/// The first column of the first row `sql` (a query or a pragma) returns.
async fn value<T: FromSql + Send + 'static>(db: &Database, sql: &'static str) -> T {
    db.call(move |connection| connection.query_row(sql, [], |row| row.get(0)))
        .await
        .unwrap()
}

#[tokio::test]
async fn failed_migration_rolls_back_schema_and_version() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("rollback.db");
    assert!(Database::open(&path, &["CREATE TABLE retained (id INTEGER); INVALID SQL;"]).is_err());

    let db = Database::open(&path, &[]).unwrap();
    let tables = "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'retained'";
    assert_eq!(value::<i64>(&db, tables).await, 0);
    assert_eq!(value::<i64>(&db, "PRAGMA user_version").await, 0);
}

#[tokio::test]
async fn file_databases_use_write_ahead_logging() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("wal.db");
    // An existing rollback-journal database at schema version 1.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE item (value INTEGER); PRAGMA user_version = 1;")
        .unwrap();
    let migrations = [
        "CREATE TABLE item (value INTEGER);",
        "INSERT INTO item VALUES (3);",
    ];

    for _ in 0..2 {
        let db = Database::open(&path, &migrations).unwrap();
        let mode: String = value(&db, "PRAGMA journal_mode").await;
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        let synchronous: i64 = value(&db, "PRAGMA synchronous").await;
        assert_eq!(synchronous, 1, "synchronous = NORMAL");
        assert_eq!(value::<i64>(&db, "PRAGMA busy_timeout").await, 5_000);
        assert_eq!(value::<i64>(&db, "PRAGMA foreign_keys").await, 1);
        // The pending migration ran once, after switching to WAL.
        assert_eq!(value::<i64>(&db, "SELECT sum(value) FROM item").await, 3);
    }
}

#[tokio::test]
async fn migration_versions_apply_once() {
    let db = Database::open(
        Path::new(":memory:"),
        &["CREATE TABLE item (value INTEGER);"],
    )
    .unwrap();
    assert_eq!(value::<String>(&db, "PRAGMA journal_mode").await, "memory");
    db.call(|connection| connection.execute("INSERT INTO item VALUES (7)", []))
        .await
        .unwrap();
    assert_eq!(value::<i64>(&db, "SELECT value FROM item").await, 7);
}

#[tokio::test]
async fn reader_sees_commits_without_waiting_for_the_writer() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(
        &directory.path().join("reader.db"),
        &["CREATE TABLE item (value INTEGER); INSERT INTO item VALUES (1);"],
    )
    .unwrap();
    let reader = db.reader().unwrap();
    let count = "SELECT count(*) FROM item";

    // The writer holds its connection inside an open transaction until released.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (started, writing) = tokio::sync::oneshot::channel();
    let writer = tokio::spawn({
        let db = db.clone();
        async move {
            db.call(move |connection| {
                let transaction = connection.transaction()?;
                transaction.execute("INSERT INTO item VALUES (2)", [])?;
                started.send(()).unwrap();
                held.recv().unwrap();
                transaction.commit()
            })
            .await
        }
    });
    writing.await.unwrap();
    let during = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        value::<i64>(&reader, count),
    )
    .await
    .expect("the reader waited for the writer");
    assert_eq!(during, 1, "uncommitted rows are not visible");
    release.send(()).unwrap();
    writer.await.unwrap().unwrap();
    assert_eq!(value::<i64>(&reader, count).await, 2);

    let write = reader
        .call(|connection| connection.execute("INSERT INTO item VALUES (3)", []))
        .await;
    assert!(write.is_err(), "the reader is read-only");
}

#[tokio::test]
async fn in_memory_reader_is_the_same_database() {
    let db = Database::open(
        Path::new(":memory:"),
        &["CREATE TABLE item (value INTEGER);"],
    )
    .unwrap();
    db.reader()
        .unwrap()
        .call(|connection| connection.execute("INSERT INTO item VALUES (1)", []))
        .await
        .unwrap();
    assert_eq!(value::<i64>(&db, "SELECT count(*) FROM item").await, 1);
}

#[tokio::test]
async fn existing_files_switch_to_incremental_vacuum_and_return_free_pages() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("vacuum.db");
    // A database written before incremental vacuum, with 4 MB of rows.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE item (value BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
             INSERT INTO item SELECT zeroblob(4096) FROM n;
             PRAGMA user_version = 1;",
        )
        .unwrap();
    let db = Database::open(&path, &["CREATE TABLE item (value BLOB);"]).unwrap();
    let pragma = |sql| value::<i64>(&db, sql);
    assert_eq!(pragma("PRAGMA auto_vacuum").await, 2);
    let rows = pragma("SELECT count(*) FROM item").await;
    assert_eq!(rows, 1000, "VACUUM keeps the rows");

    db.call(|connection| connection.execute("DELETE FROM item", []))
        .await
        .unwrap();
    assert!(pragma("PRAGMA freelist_count").await > 900);
    db.maintain_now().await.unwrap();
    assert_eq!(pragma("PRAGMA freelist_count").await, 0);
    assert!(pragma("PRAGMA page_count").await < 50);
}

#[tokio::test]
async fn opening_returns_pages_freed_before_a_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("restart.db");
    let migrations = ["CREATE TABLE item (value BLOB);"];
    let db = Database::open(&path, &migrations).unwrap();
    db.call(|connection| {
        connection.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
             INSERT INTO item SELECT zeroblob(4096) FROM n;
             DELETE FROM item;",
        )
    })
    .await
    .unwrap();
    drop(db);
    let db = Database::open(&path, &migrations).unwrap();
    assert_eq!(
        value::<i64>(&db, "PRAGMA freelist_count").await,
        0,
        "the restart did not wait out the maintenance interval"
    );
}

#[test]
fn rfc3339_text_keeps_the_stored_form() {
    // The form chrono's `to_rfc3339` wrote: `+00:00`, and 0, 3, 6 or 9 fractional digits.
    for (nanos, text) in [
        (0, "2024-05-01T12:00:00+00:00"),
        (120_000_000, "2024-05-01T12:00:00.120+00:00"),
        (123_400_000, "2024-05-01T12:00:00.123400+00:00"),
        (123_456_789, "2024-05-01T12:00:00.123456789+00:00"),
    ] {
        let time = jiff::Timestamp::new(1_714_564_800, nanos).unwrap();
        assert_eq!(super::rfc3339_text(time), text);
        assert_eq!(text.parse::<jiff::Timestamp>().unwrap(), time);
    }
}

#[test]
fn queued_writes_survive_cancellation_without_tying_up_blocking_threads() {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .max_blocking_threads(2)
        .build()
        .unwrap()
        .block_on(async {
            let db = Database::open(Path::new(":memory:"), &["CREATE TABLE item(value INTEGER)"])
                .unwrap();
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            let first = tokio::spawn(db.call(move |_| {
                started.send(()).unwrap();
                let _ = held.recv();
                Ok(())
            }));
            ready.await.unwrap();
            let (written, done) = tokio::sync::oneshot::channel();
            let mut queued = Box::pin(db.call(move |conn| {
                conn.execute("INSERT INTO item VALUES (42)", [])?;
                written.send(()).unwrap();
                Ok(())
            }));
            assert!(futures::poll!(&mut queued).is_pending());
            drop(queued);
            tokio::task::yield_now().await;
            // One thread is running the first write. The second must be free.
            let free = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                tokio::task::spawn_blocking(|| ()),
            )
            .await;
            release.send(()).unwrap();
            free.expect("waiting write occupied the last blocking thread")
                .unwrap();
            first.await.unwrap().unwrap();
            done.await.unwrap();
            assert_eq!(value::<i64>(&db, "SELECT value FROM item").await, 42);
        });
}
