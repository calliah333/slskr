//! The persistent event history (`events.db`) and `GET /api/events/history`.
//!
//! Events are written in order by one task, several per transaction when they arrive
//! together. The history keeps the newest `MAX_EVENTS` events of the last `MAX_AGE`.

use crate::sync::Locked as _;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    extract::State,
    http::{HeaderName, header::HeaderValue},
};
use jiff::Timestamp;
use rusqlite::Connection;
use serde::Deserialize;
use slskr_types::events::{Event, EventData, EventType};
use tokio::{sync::mpsc, time::MissedTickBehavior};
use uuid::Uuid;

use crate::{
    app::{AppState, Core},
    auth::Authenticated,
    db::Database,
    http::{ApiError, ApiResult, Json, Query, Routes},
};

const MIGRATIONS: &[&str] = &[
    "CREATE TABLE events (id TEXT PRIMARY KEY, timestamp TEXT NOT NULL, type TEXT NOT NULL, data TEXT)",
    // Event types and payloads use the API's snake_case names; older test events are dropped.
    "DELETE FROM events WHERE type IN ('None', 'Any', 'Noop');
     UPDATE events SET type = CASE type
         WHEN 'DownloadFileComplete' THEN 'download_file_complete'
         WHEN 'DownloadDirectoryComplete' THEN 'download_directory_complete'
         WHEN 'UploadFileComplete' THEN 'upload_file_complete'
         WHEN 'PrivateMessageReceived' THEN 'private_message_received'
         WHEN 'RoomMessageReceived' THEN 'room_message_received'
         WHEN 'SoulseekClientConnected' THEN 'server_connected'
         WHEN 'SoulseekClientDisconnected' THEN 'server_disconnected'
         ELSE type END;",
    // History pages and retention order by time.
    "CREATE INDEX events_timestamp ON events(timestamp);",
];
/// Header of `GET /api/events/history` carrying the number of recorded events.
const TOTAL_COUNT: HeaderName = HeaderName::from_static("x-total-count");
/// Events older than this are removed from the history.
const MAX_AGE: Duration = Duration::from_hours(30 * 24);
/// The history keeps at most this many (the newest) events.
const MAX_EVENTS: u32 = 10_000;
/// How often the history is pruned; the first time at startup.
const PRUNE_INTERVAL: Duration = Duration::from_hours(1);
/// Most queued events written in one transaction.
const WRITE_BATCH: usize = 256;

#[derive(Clone)]
pub struct EventService(Arc<Inner>);

struct Inner {
    database: Database,
    writer: Mutex<Option<Writer>>,
}

struct Writer {
    sender: mpsc::UnboundedSender<Event>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    offset: u32,
    #[serde(default = "default_limit")]
    limit: u32,
}
fn default_limit() -> u32 {
    100
}

impl EventService {
    /// Opens `events.db` and starts its writer, which stops when the service is dropped.
    pub fn new(core: &Core) -> anyhow::Result<Self> {
        let path = core.paths.db_dir.join("events.db");
        let database = Database::open(&path, MIGRATIONS)?;
        Ok(Self::start(database))
    }

    fn start(database: Database) -> Self {
        let (sender, queue) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_writer(database.clone(), queue));
        Self(Arc::new(Inner {
            database,
            writer: Mutex::new(Some(Writer { sender, task })),
        }))
    }

    /// Close admission across all service clones, then drain every accepted batch.
    pub(crate) async fn stop(&self) -> anyhow::Result<()> {
        let writer = self.0.writer.locked().take();
        if let Some(Writer { sender, task }) = writer {
            drop(sender);
            task.await?;
        }
        Ok(())
    }

    /// Records an event in the history.
    pub fn raise(&self, data: EventData) {
        let event = Event::new(Uuid::new_v4().to_string(), Timestamp::now(), data);
        if let Some(writer) = self.0.writer.locked().as_ref()
            && writer.sender.send(event).is_err()
        {
            tracing::error!("event writer stopped unexpectedly");
        }
    }
}

/// Persists queued events in order and prunes the history periodically.
async fn run_writer(database: Database, mut queue: mpsc::UnboundedReceiver<Event>) {
    let mut prune_timer = tokio::time::interval(PRUNE_INTERVAL);
    prune_timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let mut batch = Vec::new();
        tokio::select! {
            received = queue.recv_many(&mut batch, WRITE_BATCH) => {
                if received == 0 {
                    break;
                }
                if let Err(error) = database.call(move |conn| insert(conn, &batch)).await {
                    tracing::error!(%error, "failed to persist events");
                }
            }
            _ = prune_timer.tick() => {
                if let Err(error) = database.call(|conn| prune(conn, Timestamp::now())).await {
                    tracing::warn!(%error, "could not prune the event history");
                }
            }
        }
    }
}

fn insert(conn: &mut Connection, events: &[Event]) -> rusqlite::Result<()> {
    let transaction = conn.transaction()?;
    {
        let mut statement = transaction.prepare_cached(
            "INSERT OR REPLACE INTO events (id, timestamp, type, data) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for event in events {
            statement.execute(rusqlite::params![
                event.id,
                crate::db::rfc3339_text(event.timestamp),
                event.kind.as_str(),
                event.data.to_string()
            ])?;
        }
    }
    transaction.commit()
}

/// Removes events older than [`MAX_AGE`] and all but the newest [`MAX_EVENTS`].
fn prune(conn: &Connection, now: Timestamp) -> rusqlite::Result<usize> {
    let cutoff = now.checked_sub(MAX_AGE).unwrap_or(Timestamp::MIN);
    let expired = conn
        .prepare_cached("DELETE FROM events WHERE timestamp < ?1")?
        .execute([crate::db::rfc3339_text(cutoff)])?;
    // Use the same tie-breaker as page(), even for a burst at one timestamp.
    // The subquery is NULL while there are fewer events than the cap.
    let excess = conn
        .prepare_cached(
            "DELETE FROM events WHERE (timestamp, rowid) <
                (SELECT timestamp, rowid FROM events ORDER BY timestamp DESC, rowid DESC LIMIT 1 OFFSET ?1 - 1)",
        )?
        .execute([MAX_EVENTS])?;
    Ok(expired + excess)
}

/// Newest first; unreadable rows are skipped.
fn page(conn: &Connection, offset: u32, limit: u32) -> rusqlite::Result<(Vec<Event>, i64)> {
    let count: i64 = conn
        .prepare_cached("SELECT COUNT(*) FROM events")?
        .query_row([], |row| row.get(0))?;
    let mut stmt = conn.prepare_cached(
        "SELECT id, timestamp, type, data FROM events ORDER BY timestamp DESC, rowid DESC LIMIT ?1 OFFSET ?2",
    )?;
    let mut rows = stmt.query(rusqlite::params![limit, offset])?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        let timestamp = row.get_ref(1)?.as_str()?.parse::<Timestamp>();
        let kind = EventType::parse(row.get_ref(2)?.as_str()?);
        let (Ok(timestamp), Some(kind)) = (timestamp, kind) else {
            continue;
        };
        let data = row
            .get_ref(3)?
            .as_str_or_null()?
            .and_then(|data| serde_json::from_str(data).ok())
            .unwrap_or_default();
        events.push(Event {
            id: row.get(0)?,
            timestamp,
            kind,
            data,
        });
    }
    Ok((events, count))
}

pub fn routes() -> Routes {
    Routes::new().get("/api/events/history", history)
}

async fn history(
    _auth: Authenticated,
    State(state): State<AppState>,
    Query(Page { offset, limit }): Query<Page>,
) -> ApiResult<([(HeaderName, HeaderValue); 1], Json<Vec<Event>>)> {
    if limit == 0 {
        return Err(ApiError::bad_request("limit must be greater than zero"));
    }
    let database = &state.services.events.0.database;
    let (events, count) = database.call(move |conn| page(conn, offset, limit)).await?;
    Ok(([(TOTAL_COUNT, HeaderValue::from(count))], Json(events)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use slskr_types::events::EventData;

    fn event(at: Timestamp) -> Event {
        Event::new(Uuid::new_v4().to_string(), at, EventData::ServerConnected)
    }

    #[tokio::test]
    async fn shutdown_drains_multiple_batches_while_producers_still_exist() {
        let db = Database::open(std::path::Path::new(":memory:"), MIGRATIONS).unwrap();
        let service = EventService::start(db.clone());
        let producer = service.clone();
        for _ in 0..WRITE_BATCH * 2 + 1 {
            producer.raise(EventData::ServerConnected);
        }
        service.stop().await.unwrap();
        producer.raise(EventData::ServerConnected);
        let (_, count) = db.call(|conn| page(conn, 0, 1)).await.unwrap();
        assert_eq!(count as usize, WRITE_BATCH * 2 + 1);
    }

    #[tokio::test]
    async fn simultaneous_events_paginate_and_prune_in_insertion_order() {
        let db = Database::open(std::path::Path::new(":memory:"), MIGRATIONS).unwrap();
        db.call(|conn| {
            let now = Timestamp::now();
            let events: Vec<_> = (0..MAX_EVENTS + 2).map(|_| event(now)).collect();
            insert(conn, &events)?;
            assert_eq!(prune(conn, now)?, 2);
            let (last, count) = page(conn, MAX_EVENTS - 2, 3)?;
            assert_eq!(count, i64::from(MAX_EVENTS));
            assert_eq!(last, [events[3].clone(), events[2].clone()]);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn history_is_newest_first_and_pruned_by_age_and_count() {
        let db = Database::open(std::path::Path::new(":memory:"), MIGRATIONS).unwrap();
        let now = Timestamp::now();
        let old = event(now - jiff::SignedDuration::from_hours(24 * 31));
        // More than the cap, one second apart, the newest last.
        let recent: Vec<_> = (0..MAX_EVENTS + 5)
            .map(|i| event(now - jiff::SignedDuration::from_secs(i64::from(MAX_EVENTS + 5 - i))))
            .collect();
        let newest = recent.last().unwrap().id.clone();
        let oldest_kept = recent[5].id.clone();
        let mut all = vec![old];
        all.extend(recent);
        db.call(move |conn| insert(conn, &all)).await.unwrap();

        let (events, count) = db.call(|conn| page(conn, 0, 2)).await.unwrap();
        assert_eq!(count, i64::from(MAX_EVENTS) + 6);
        assert_eq!(events[0].id, newest);
        assert!(events[0].timestamp > events[1].timestamp);

        let removed = db.call(move |conn| prune(conn, now)).await.unwrap();
        assert_eq!(removed, 6);
        let (events, count) = db
            .call(|conn| page(conn, MAX_EVENTS - 1, 10))
            .await
            .unwrap();
        assert_eq!(count, i64::from(MAX_EVENTS));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, oldest_kept);
        assert_eq!(db.call(move |conn| prune(conn, now)).await.unwrap(), 0);
    }
}
