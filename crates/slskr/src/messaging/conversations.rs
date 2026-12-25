//! Persistent private conversations and message delivery acknowledgements.

use axum::{extract::State, http::StatusCode};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params, types::Type};
use serde::Deserialize;
use slskr_types::{
    conversations::{Conversation, MessageDirection, PrivateMessage, SendMessage},
    events::EventData,
    realtime::{Event as LiveEvent, Topic},
};
use tokio::sync::broadcast::error::RecvError;

use crate::{
    app::{AppState, Core},
    auth::{Authenticated, RequireReadWrite},
    db::Database,
    events::EventService,
    http::{ApiError, ApiResult, Json, Path, Query, Routes},
    realtime::EventBus,
};

const MIGRATIONS: &[&str] = &[
    "CREATE TABLE conversations (username TEXT PRIMARY KEY, is_active INTEGER NOT NULL DEFAULT 1);
     CREATE TABLE private_messages (
        username TEXT NOT NULL, id INTEGER NOT NULL, timestamp TEXT NOT NULL,
        direction TEXT NOT NULL, message TEXT NOT NULL, is_acknowledged INTEGER NOT NULL DEFAULT 0,
        was_replayed INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(username, id, timestamp)
     );
     CREATE INDEX ix_private_messages_username ON private_messages(username);",
    "DROP INDEX ix_private_messages_username;
     CREATE INDEX ix_private_messages_history ON private_messages(username, timestamp);
     CREATE INDEX ix_private_messages_unread ON private_messages(username, id) WHERE is_acknowledged = 0;",
    // Bumped whenever a (replayed) message is reset to unacknowledged, so an acknowledgement
    // only commits rows that were not reset while its network ACK was in flight.
    "ALTER TABLE private_messages ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;",
];

const HISTORY_LIMIT: usize = 100;

/// Stores an incoming message; a replay of a stored one resets it to unacknowledged.
const RECEIVE: &str = "INSERT INTO private_messages(username,id,timestamp,direction,message,is_acknowledged,was_replayed)
     VALUES (?1,?2,?3,'In',?4,0,?5)
     ON CONFLICT(username,id,timestamp) DO UPDATE
     SET is_acknowledged=0, was_replayed=excluded.was_replayed, revision=revision+1";

#[derive(Clone)]
pub struct ConversationService {
    db: Database,
    client: soulseek::SoulseekClient,
    events: EventService,
    /// The `conversations` topic: changes are published after they are committed.
    bus: EventBus,
    // No lock is held across network I/O. Instead, a replay that resets a message while its
    // ACK is in flight bumps `revision`, so `mark_acknowledged` skips it, and `close` only
    // deactivates a conversation that has no unacknowledged messages left.
}

impl ConversationService {
    pub fn new(core: &Core, events: &EventService) -> anyhow::Result<Self> {
        let db = Database::open(&core.paths.db_dir.join("messaging.db"), MIGRATIONS)?;
        Ok(Self {
            db,
            client: core.client.clone(),
            events: events.clone(),
            bus: core.bus.clone(),
        })
    }

    /// The open conversations for the `conversations` topic snapshot, with the bus
    /// sequence number they include.
    pub(crate) async fn snapshot(&self) -> (u64, Vec<Conversation>) {
        // Changes are published after their commit: read the number first.
        let seq = self.bus.seq();
        let list = self.list(false, false).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not list conversations");
            Vec::new()
        });
        (seq, list)
    }

    pub fn start(&self, app: AppState) {
        let service = self.clone();
        let mut events = self.client.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = app.shutdown.cancelled() => break,
                    event = events.recv() => match event {
                        Ok(soulseek::Event::PrivateMessageReceived(message)) => {
                            if app.services.users.is_blacklisted(&message.username, None) {
                                continue;
                            }
                            if let Err(error) = service.receive(message).await {
                                tracing::error!(%error, "failed to record private message");
                            }
                        }
                        Err(RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "private message event receiver lagged");
                        }
                        Err(RecvError::Closed) => break,
                        _ => {}
                    },
                }
            }
        });
    }

    async fn receive(&self, message: soulseek::PrivateMessage) -> anyhow::Result<()> {
        let bus = self.bus.clone();
        let message = self
            .db
            .call(move |db| {
                let record = PrivateMessage {
                    timestamp: Timestamp::try_from(message.timestamp)
                        .unwrap_or_else(|_| Timestamp::now()),
                    id: message.id as i32,
                    username: message.username,
                    direction: MessageDirection::In,
                    message: message.message,
                    is_acknowledged: false,
                    is_replayed: message.replayed,
                };
                let tx = db.transaction()?;
                activate(&tx, &record.username)?;
                tx.execute(
                    RECEIVE,
                    params![
                        record.username,
                        record.id,
                        crate::db::rfc3339_text(record.timestamp),
                        record.message,
                        record.is_replayed
                    ],
                )?;
                tx.commit()?;
                publish_message(&bus, db, &record);
                Ok(record)
            })
            .await?;
        self.events
            .raise(EventData::PrivateMessageReceived(message));
        Ok(())
    }

    async fn messages(
        &self,
        username: String,
        unacknowledged: bool,
    ) -> anyhow::Result<Option<Vec<PrivateMessage>>> {
        self.db
            .call(move |db| {
                if !exists(db, &username, false)? {
                    return Ok(None);
                }
                recent_messages(db, &username, unacknowledged).map(Some)
            })
            .await
    }

    async fn conversation(
        &self,
        username: String,
        include_messages: bool,
    ) -> anyhow::Result<Option<Conversation>> {
        self.db
            .call(move |db| {
                let mut conversation = conversation_summary(db, &username)?;
                if include_messages && let Some(conversation) = &mut conversation {
                    conversation.messages = Some(recent_messages(db, &username, false)?);
                }
                Ok(conversation)
            })
            .await
    }

    async fn list(
        &self,
        include_inactive: bool,
        unacked_only: bool,
    ) -> anyhow::Result<Vec<Conversation>> {
        self.db
            .call(move |db| {
                let mut stmt = db.prepare_cached(
                    "SELECT c.username, c.is_active, coalesce(unread.count, 0)
                 FROM conversations c
                 LEFT JOIN (
                    SELECT username, count(*) AS count FROM private_messages
                    WHERE is_acknowledged = 0 GROUP BY username
                 ) unread ON unread.username = c.username
                 WHERE (?1 OR c.is_active = 1) AND (?2 = 0 OR unread.count IS NOT NULL)
                 ORDER BY c.username",
                )?;
                stmt.query_map(params![include_inactive, unacked_only], read_conversation)?
                    .collect()
            })
            .await
    }

    async fn acknowledge(&self, username: String, id: Option<i32>) -> ApiResult<bool> {
        let selected = self
            .db
            .call({
                let username = username.clone();
                move |db| unacknowledged_messages(db, &username, id)
            })
            .await?;
        let Some(mut selected) = selected else {
            return Ok(false);
        };

        let mut sent = 0;
        let mut failure = None;
        for &(_, id, _) in &selected {
            if let Err(error) = self.client.acknowledge_private_message(id as u32).await {
                failure = Some(error);
                break;
            }
            sent += 1;
        }
        if sent != 0 {
            selected.truncate(sent);
            let bus = self.bus.clone();
            self.db
                .call(move |db| {
                    mark_acknowledged(db, &selected)?;
                    publish_summary(&bus, db, &username);
                    Ok(())
                })
                .await?;
        }
        if let Some(error) = failure {
            return Err(error.into());
        }
        Ok(true)
    }

    async fn close(&self, username: String) -> ApiResult<bool> {
        let active = self
            .db
            .call({
                let username = username.clone();
                move |db| exists(db, &username, true)
            })
            .await?;
        if !active {
            return Ok(false);
        }
        self.acknowledge(username.clone(), None).await?;
        let bus = self.bus.clone();
        self.db
            .call(move |db| {
                deactivate(db, &username)?;
                publish_summary(&bus, db, &username);
                Ok(())
            })
            .await?;
        Ok(true)
    }

    async fn send(&self, username: String, message: String) -> ApiResult<PrivateMessage> {
        self.client
            .send_private_message(&username, &message)
            .await?;
        let record = PrivateMessage {
            id: 0,
            timestamp: Timestamp::now(),
            username: username.clone(),
            direction: MessageDirection::Out,
            message: message.clone(),
            is_acknowledged: true,
            is_replayed: false,
        };
        let timestamp = crate::db::rfc3339_text(record.timestamp);
        let (bus, published) = (self.bus.clone(), record.clone());
        self.db.call(move |db| {
            let tx = db.transaction()?;
            activate(&tx, &username)?;
            tx.execute(
                "INSERT INTO private_messages(username,id,timestamp,direction,message,is_acknowledged,was_replayed)
                 VALUES (?1,0,?2,'Out',?3,1,0)",
                params![username, timestamp, message],
            )?;
            tx.commit()?;
            publish_message(&bus, db, &published);
            Ok(())
        }).await?;
        Ok(record)
    }
}

/// One conversation without its messages.
fn conversation_summary(db: &Connection, username: &str) -> rusqlite::Result<Option<Conversation>> {
    db.query_row(
        "SELECT c.username, c.is_active,
            (SELECT count(*) FROM private_messages m
             WHERE m.username = c.username AND m.is_acknowledged = 0)
         FROM conversations c WHERE c.username = ?1",
        [username],
        read_conversation,
    )
    .optional()
}

// Changes are published on the database connection right after their commit, so a
// snapshot (read after `EventBus::seq`) and the events are ordered by the connection lock,
// and summaries of one conversation are published in the order the changes were made.

/// Publishes a conversation's current summary to `conversations` subscribers.
fn publish_summary(bus: &EventBus, db: &Connection, username: &str) {
    if !bus.wants(Topic::Conversations) {
        return;
    }
    match conversation_summary(db, username) {
        Ok(Some(conversation)) => bus.publish(&LiveEvent::ConversationUpdated(conversation)),
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "could not read a conversation to publish"),
    }
}

/// Publishes a new message and its conversation's summary.
fn publish_message(bus: &EventBus, db: &Connection, message: &PrivateMessage) {
    if bus.wants(Topic::Conversations) {
        bus.publish(&LiveEvent::ConversationMessage(message.clone()));
        publish_summary(bus, db, &message.username);
    }
}

fn activate(db: &Connection, username: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO conversations(username,is_active) VALUES (?1,1)
         ON CONFLICT(username) DO UPDATE SET is_active=1",
        [username],
    )?;
    Ok(())
}

fn exists(db: &Connection, username: &str, active_only: bool) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE username = ?1 AND (?2 = 0 OR is_active = 1))",
        params![username, active_only],
        |row| row.get(0),
    )
}

fn read_conversation(row: &Row<'_>) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        username: row.get(0)?,
        is_active: row.get(1)?,
        unacknowledged_count: row.get(2)?,
        messages: None,
    })
}

fn read_message(row: &Row<'_>) -> rusqlite::Result<PrivateMessage> {
    let timestamp = row
        .get_ref(0)?
        .as_str()?
        .parse::<Timestamp>()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
        })?;
    let direction = match row.get_ref(3)?.as_str()? {
        "In" => MessageDirection::In,
        "Out" => MessageDirection::Out,
        _ => {
            return Err(rusqlite::Error::InvalidColumnType(
                3,
                "direction".into(),
                Type::Text,
            ));
        }
    };
    Ok(PrivateMessage {
        timestamp,
        direction,
        id: row.get(1)?,
        username: row.get(2)?,
        message: row.get(4)?,
        is_acknowledged: row.get(5)?,
        is_replayed: row.get(6)?,
    })
}

fn recent_messages(
    db: &Connection,
    username: &str,
    unacknowledged: bool,
) -> rusqlite::Result<Vec<PrivateMessage>> {
    // Walk the history index newest first. Apply the unread filter only
    // inside this window, then reverse in memory instead of sorting in SQL.
    let mut stmt = db.prepare_cached(
        "SELECT timestamp,id,username,direction,message,is_acknowledged,was_replayed
         FROM private_messages WHERE username = ?1
         ORDER BY timestamp DESC, rowid DESC LIMIT ?2",
    )?;
    let mut rows = stmt.query(params![username, HISTORY_LIMIT as u32])?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next()? {
        if !unacknowledged || !row.get::<_, bool>(5)? {
            messages.push(read_message(row)?);
        }
    }
    messages.reverse();
    Ok(messages)
}

fn unacknowledged_messages(
    db: &Connection,
    username: &str,
    id: Option<i32>,
) -> rusqlite::Result<Option<Vec<(i64, i32, i64)>>> {
    let known = match id {
        Some(id) => db.query_row(
            "SELECT EXISTS(SELECT 1 FROM private_messages WHERE username = ?1 AND id = ?2)",
            params![username, id],
            |row| row.get(0),
        )?,
        None => exists(db, username, false)?,
    };
    if !known {
        return Ok(None);
    }
    // Keep both columns of the partial unread index usable for a single ACK.
    let select = |sql: &str, params: &[&dyn rusqlite::ToSql]| {
        db.prepare_cached(sql)?
            .query_map(params, |row| row.try_into())?
            .collect::<rusqlite::Result<_>>()
            .map(Some)
    };
    match id {
        Some(id) => select(
            "SELECT rowid, id, revision FROM private_messages
             WHERE username = ?1 AND id = ?2 AND is_acknowledged = 0",
            params![username, id],
        ),
        None => select(
            "SELECT rowid, id, revision FROM private_messages
             WHERE username = ?1 AND is_acknowledged = 0",
            params![username],
        ),
    }
}

/// Marks the selected rows acknowledged, skipping any a replay reset after selection.
fn mark_acknowledged(db: &mut Connection, messages: &[(i64, i32, i64)]) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    {
        let mut update = tx.prepare_cached(
            "UPDATE private_messages SET is_acknowledged = 1 WHERE rowid = ?1 AND revision = ?2",
        )?;
        for &(rowid, _, revision) in messages {
            update.execute([rowid, revision])?;
        }
    }
    tx.commit()
}

/// Deactivates a conversation unless a message arrived (or was reset) since it was acknowledged.
fn deactivate(db: &Connection, username: &str) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE conversations SET is_active = 0 WHERE username = ?1 AND NOT EXISTS(
            SELECT 1 FROM private_messages WHERE username = ?1 AND is_acknowledged = 0)",
        [username],
    )?;
    Ok(())
}

pub fn routes() -> Routes {
    Routes::new()
        .get("/api/conversations", list)
        .get("/api/conversations/{username}", get_one)
        .delete("/api/conversations/{username}", close)
        .post("/api/conversations/{username}/ack", ack_all)
        .get("/api/conversations/{username}/messages", messages)
        .post("/api/conversations/{username}/messages", send)
        .post("/api/conversations/{username}/messages/{id}/ack", ack_one)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ListQuery {
    include_inactive: bool,
    unacknowledged_only: bool,
}

#[derive(Deserialize)]
struct GetQuery {
    #[serde(default = "yes")]
    include_messages: bool,
}

fn yes() -> bool {
    true
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct MessageQuery {
    unacknowledged_only: bool,
}

async fn list(
    _: Authenticated,
    State(conversations): State<ConversationService>,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Vec<Conversation>>> {
    Ok(Json(
        conversations
            .list(q.include_inactive, q.unacknowledged_only)
            .await?,
    ))
}

async fn get_one(
    _: Authenticated,
    State(conversations): State<ConversationService>,
    Path(username): Path<String>,
    Query(q): Query<GetQuery>,
) -> ApiResult<Json<Conversation>> {
    conversations
        .conversation(username, q.include_messages)
        .await?
        .map(Json)
        .ok_or_else(ApiError::not_found)
}

async fn messages(
    _: Authenticated,
    State(conversations): State<ConversationService>,
    Path(username): Path<String>,
    Query(q): Query<MessageQuery>,
) -> ApiResult<Json<Vec<PrivateMessage>>> {
    conversations
        .messages(username, q.unacknowledged_only)
        .await?
        .map(Json)
        .ok_or_else(ApiError::not_found)
}

async fn ack_all(
    _: RequireReadWrite,
    State(conversations): State<ConversationService>,
    Path(username): Path<String>,
) -> ApiResult<StatusCode> {
    ApiError::no_content_if(conversations.acknowledge(username, None).await?)
}

async fn ack_one(
    _: RequireReadWrite,
    State(conversations): State<ConversationService>,
    Path((username, id)): Path<(String, i32)>,
) -> ApiResult<StatusCode> {
    ApiError::no_content_if(conversations.acknowledge(username, Some(id)).await?)
}

async fn close(
    _: RequireReadWrite,
    State(conversations): State<ConversationService>,
    Path(username): Path<String>,
) -> ApiResult<StatusCode> {
    ApiError::no_content_if(conversations.close(username).await?)
}

/// Sends a message (201 with the stored message).
async fn send(
    _: RequireReadWrite,
    State(app): State<AppState>,
    Path(username): Path<String>,
    Json(request): Json<SendMessage>,
) -> ApiResult<(StatusCode, Json<PrivateMessage>)> {
    if request.message.is_empty() {
        return Err(ApiError::bad_request("message must not be empty"));
    }
    if app.services.users.is_blacklisted(&username, None) {
        return Err(ApiError::Conflict(format!("{username} is blacklisted")));
    }
    let message = app
        .services
        .conversations
        .send(username, request.message)
        .await?;
    Ok((StatusCode::CREATED, Json(message)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_message_to_a_blacklisted_user_is_refused() {
        use axum::{body::Body, extract::ConnectInfo, http::Request};
        use tower::ServiceExt as _;
        let dir = tempfile::tempdir().unwrap();
        let config =
            "[soulseek]\nconnect = false\n[web]\nauth = false\n[blacklist]\nusers = [\"bob\"]\n";
        let app = crate::bootstrap::test_app(dir.path(), config, &[])
            .await
            .unwrap();
        let local: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let request = Request::post("/api/conversations/bob/messages")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .extension(ConnectInfo(local))
            .body(Body::from(r#"{"message":"hi"}"#))
            .unwrap();
        let response = crate::bootstrap::router(&app).oneshot(request).await;
        assert_eq!(response.unwrap().status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn acknowledging_is_independent_of_history_limit_and_only_marks_selected_rows() {
        let db = Database::open(std::path::Path::new(":memory:"), MIGRATIONS).unwrap();
        db.call(|db| {
            activate(db, "alice")?;
            assert_eq!(unacknowledged_messages(db, "missing", None)?, None);
            assert_eq!(unacknowledged_messages(db, "alice", Some(0))?, None);
            let first = Timestamp::now();
            for id in 1..=102 {
                db.execute(
                    "INSERT INTO private_messages (username,id,timestamp,direction,message,is_acknowledged)
                     VALUES ('alice',?1,?2,'In','hello',?3)",
                    params![id, crate::db::rfc3339_text(first + jiff::SignedDuration::from_secs(id)), id > 2],
                )?;
            }
            let recent = recent_messages(db, "alice", false)?;
            assert_eq!(recent.len(), HISTORY_LIMIT);
            assert_eq!(recent.first().unwrap().id, 3);
            assert_eq!(recent.last().unwrap().id, 102);
            assert!(recent_messages(db, "alice", true)?.is_empty());
            let all = unacknowledged_messages(db, "alice", None)?.unwrap();
            assert_eq!(all.len(), 2);
            let first = unacknowledged_messages(db, "alice", Some(1))?.unwrap();
            assert_eq!(first.len(), 1);
            mark_acknowledged(db, &first)?;
            assert!(unacknowledged_messages(db, "alice", Some(1))?.unwrap().is_empty());
            assert_eq!(unacknowledged_messages(db, "alice", None)?.unwrap().iter().map(|&(_, id, _)| id).collect::<Vec<_>>(), vec![2]);
            Ok(())
        }).await.unwrap();
    }

    #[tokio::test]
    async fn replay_during_ack_keeps_message_unread_and_conversation_open() {
        let db = Database::open(std::path::Path::new(":memory:"), MIGRATIONS).unwrap();
        db.call(|db| {
            activate(db, "alice")?;
            let upsert = |db: &Connection| {
                db.execute(
                    RECEIVE,
                    params!["alice", 7, "2026-01-01T00:00:00+00:00", "hi", true],
                )
            };
            upsert(db)?;
            let selected = unacknowledged_messages(db, "alice", None)?.unwrap();
            // The server replays the message while the ACK is in flight.
            upsert(db)?;
            mark_acknowledged(db, &selected)?;
            assert_eq!(
                unacknowledged_messages(db, "alice", None)?.unwrap().len(),
                1
            );
            deactivate(db, "alice")?;
            assert!(exists(db, "alice", true)?);

            let selected = unacknowledged_messages(db, "alice", None)?.unwrap();
            mark_acknowledged(db, &selected)?;
            assert!(
                unacknowledged_messages(db, "alice", None)?
                    .unwrap()
                    .is_empty()
            );
            deactivate(db, "alice")?;
            assert!(!exists(db, "alice", true)?);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn messages_and_summaries_are_published_to_the_conversations_topic() {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::bootstrap::test_app(dir.path(), "[soulseek]\nconnect = false\n", &[])
            .await
            .unwrap();
        let service = app.services.conversations.clone();
        let incoming = || soulseek::PrivateMessage {
            id: 7,
            timestamp: std::time::SystemTime::UNIX_EPOCH,
            username: "alice".into(),
            message: "hi".into(),
            is_admin: false,
            replayed: false,
        };
        let mut events = app.bus.receiver();
        // No subscribers: nothing is published.
        service.receive(incoming()).await.unwrap();
        assert!(events.try_recv().is_err());

        let mut connection = app.bus.connection();
        connection.subscribe(Topic::Conversations);
        let (seq, list) = service.snapshot().await;
        assert_eq!(seq, app.bus.seq());
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].unacknowledged_count, 1);

        // A replay resets the message; both the message and the summary are published.
        service.receive(incoming()).await.unwrap();
        let mut next = || {
            let published = events.try_recv().expect("an event");
            serde_json::from_str::<LiveEvent>(published.frame.as_str()).unwrap()
        };
        let LiveEvent::ConversationMessage(message) = next() else {
            panic!("expected conversation_message")
        };
        assert_eq!((message.id, message.direction), (7, MessageDirection::In));
        assert_eq!(
            next(),
            LiveEvent::ConversationUpdated(Conversation {
                username: "alice".into(),
                is_active: true,
                unacknowledged_count: 1,
                messages: None,
            })
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn query_switches_use_snake_case() {
        let query: ListQuery =
            serde_json::from_str(r#"{"include_inactive":true,"unacknowledged_only":true}"#)
                .unwrap();
        assert!(query.include_inactive && query.unacknowledged_only);
        let query: GetQuery = serde_json::from_str(r#"{"include_messages":false}"#).unwrap();
        assert!(!query.include_messages);
        let query: GetQuery = serde_json::from_str("{}").unwrap();
        assert!(query.include_messages);
    }
}
