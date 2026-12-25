//! Server-side sign-in sessions behind the `slskr_session` cookie.
//!
//! A token is 32 random bytes, base64url encoded, handed to the browser once. Only its
//! SHA-256 hash is kept: in memory for synchronous lookups and in `db/sessions.db` so
//! sessions survive restarts. Active sessions refresh after half the TTL or one hour,
//! whichever comes first. Database writes go through a single
//! task, in order, so a refresh can never resurrect a deleted session.

use crate::sync::Shared as _;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use base64::Engine as _;
#[cfg(test)]
use jiff::SignedDuration;
use jiff::Timestamp;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::Role;
use crate::db::Database;

/// Name of the session cookie.
pub const COOKIE_NAME: &str = "slskr_session";
/// Upper bound on the interval between refreshes of an active session.
pub const REFRESH_INTERVAL: Duration = Duration::from_hours(1);
/// How often expired sessions are removed.
pub const PRUNE_INTERVAL: Duration = Duration::from_hours(1);
/// Default session lifetime (`web.session_ttl`).
pub const DEFAULT_TTL: Duration = Duration::from_hours(30 * 24);

const TOKEN_BYTES: usize = 32;

const MIGRATIONS: &[&str] = &["
CREATE TABLE sessions (
    token_hash BLOB PRIMARY KEY NOT NULL,
    username TEXT NOT NULL,
    role TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL
);
CREATE INDEX sessions_expires_at ON sessions (expires_at);
CREATE TABLE meta (key TEXT PRIMARY KEY NOT NULL, value BLOB NOT NULL);
"];

type TokenHash = [u8; 32];

/// A stored session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub username: String,
    pub role: Role,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub last_seen_at: Timestamp,
}

enum Write {
    Insert(TokenHash, SessionRecord),
    Touch {
        hash: TokenHash,
        expires_at: Timestamp,
        last_seen_at: Timestamp,
    },
    Delete(TokenHash),
    /// Credentials changed: drop every session and remember the new fingerprint.
    Reset(Vec<u8>),
    Prune(Timestamp),
    Flush,
}

type Command = (Write, Option<oneshot::Sender<anyhow::Result<()>>>);

struct Inner {
    sessions: RwLock<HashMap<TokenHash, SessionRecord>>,
    /// Advanced under the sessions write lock on credential changes.
    generation: AtomicU64,
    ttl_ms: AtomicU64,
    /// Salt of the credential fingerprint stored next to the sessions.
    salt: [u8; 16],
    /// `None` for memory-only stores.
    writer: Option<mpsc::UnboundedSender<Command>>,
}

/// Session registry; cheap to clone.
#[derive(Clone)]
pub struct SessionStore {
    inner: Arc<Inner>,
}

fn timestamp(time: Timestamp) -> String {
    // Fixed width, so SQL text comparison orders like time.
    format!("{time:.3}")
}

/// SHA-256 of a presented token; `None` unless it is a well-formed token.
fn hash_token(token: &str) -> Option<TokenHash> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.trim())
        .ok()
        .filter(|bytes| bytes.len() == TOKEN_BYTES)?;
    Some(Sha256::digest(bytes).into())
}

/// Salted digest identifying the web credentials the sessions were issued for.
fn fingerprint(salt: &[u8], username: &str, password: &str) -> Vec<u8> {
    let mut digest = Sha256::new();
    digest.update(salt);
    digest.update((username.len() as u64).to_le_bytes());
    digest.update(username.as_bytes());
    digest.update(password.as_bytes());
    digest.finalize().to_vec()
}

fn apply(connection: &mut rusqlite::Connection, write: &Write) -> rusqlite::Result<()> {
    match write {
        Write::Insert(hash, record) => {
            connection
                .prepare_cached(
                    "INSERT OR REPLACE INTO sessions
                 (token_hash, username, role, created_at, expires_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    &hash[..],
                    record.username,
                    record.role.as_str(),
                    timestamp(record.created_at),
                    timestamp(record.expires_at),
                    timestamp(record.last_seen_at),
                ])?;
        }
        Write::Touch {
            hash,
            expires_at,
            last_seen_at,
        } => {
            connection
                .prepare_cached(
                    "UPDATE sessions SET expires_at = ?2, last_seen_at = ?3 WHERE token_hash = ?1",
                )?
                .execute(params![
                    &hash[..],
                    timestamp(*expires_at),
                    timestamp(*last_seen_at)
                ])?;
        }
        Write::Delete(hash) => {
            connection
                .prepare_cached("DELETE FROM sessions WHERE token_hash = ?1")?
                .execute(params![&hash[..]])?;
        }
        Write::Reset(fingerprint) => {
            let transaction = connection.transaction()?;
            transaction.execute("DELETE FROM sessions", [])?;
            transaction.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('credentials', ?1)",
                params![fingerprint],
            )?;
            transaction.commit()?;
        }
        Write::Prune(now) => {
            connection.execute(
                "DELETE FROM sessions WHERE expires_at <= ?1",
                params![timestamp(*now)],
            )?;
        }
        Write::Flush => {}
    }
    Ok(())
}

async fn run_writer(database: Database, mut commands: mpsc::UnboundedReceiver<Command>) {
    while let Some((write, done)) = commands.recv().await {
        let result = database
            .call(move |connection| apply(connection, &write))
            .await;
        match done {
            Some(done) => {
                let _ = done.send(result);
            }
            None => {
                if let Err(error) = result {
                    warn!(%error, "could not update sessions database");
                }
            }
        }
    }
}

impl SessionStore {
    fn with(
        sessions: HashMap<TokenHash, SessionRecord>,
        ttl: Duration,
        salt: [u8; 16],
        writer: Option<mpsc::UnboundedSender<Command>>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                sessions: RwLock::new(sessions),
                generation: AtomicU64::new(0),
                ttl_ms: AtomicU64::new(u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX)),
                salt,
                writer,
            }),
        }
    }

    /// A store that keeps sessions in memory only (tests, tools).
    pub fn memory(ttl: Duration) -> Self {
        Self::with(HashMap::new(), ttl, crate::random(), None)
    }

    /// Opens (or creates) the sessions database and loads unexpired sessions. Sessions
    /// issued for other web credentials than `username`/`password` (the password material,
    /// see [`super::credential_secret`]) are discarded.
    pub async fn open(
        path: &Path,
        ttl: Duration,
        username: &str,
        password: &str,
    ) -> anyhow::Result<Self> {
        let database = Database::open(path, MIGRATIONS)?;
        let (username, password) = (username.to_owned(), password.to_owned());
        let now = Timestamp::now();
        let (salt, sessions) = database
            .call(move |connection| {
                let transaction = connection.transaction()?;
                let stored_salt: Option<Vec<u8>> = transaction
                    .query_row("SELECT value FROM meta WHERE key = 'salt'", [], |row| {
                        row.get(0)
                    })
                    .optional()?;
                let salt: [u8; 16] = match stored_salt.and_then(|salt| salt.try_into().ok()) {
                    Some(salt) => salt,
                    None => {
                        let salt: [u8; 16] = crate::random();
                        transaction.execute(
                            "INSERT OR REPLACE INTO meta (key, value) VALUES ('salt', ?1)",
                            params![&salt[..]],
                        )?;
                        salt
                    }
                };
                let expected = fingerprint(&salt, &username, &password);
                let stored: Option<Vec<u8>> = transaction
                    .query_row(
                        "SELECT value FROM meta WHERE key = 'credentials'",
                        [],
                        |row| row.get(0),
                    )
                    .optional()?;
                if stored.as_deref() != Some(expected.as_slice()) {
                    transaction.execute("DELETE FROM sessions", [])?;
                    transaction.execute(
                        "INSERT OR REPLACE INTO meta (key, value) VALUES ('credentials', ?1)",
                        params![expected],
                    )?;
                }
                transaction.execute(
                    "DELETE FROM sessions WHERE expires_at <= ?1",
                    params![timestamp(now)],
                )?;
                let mut sessions = HashMap::new();
                {
                    let mut statement = transaction.prepare(
                        "SELECT token_hash, username, role, created_at, expires_at, last_seen_at
                         FROM sessions",
                    )?;
                    let rows = statement.query_map([], |row| {
                        <(Vec<u8>, String, String, String, String, String)>::try_from(row)
                    })?;
                    for row in rows {
                        let (hash, username, role, created, expires, seen) = row?;
                        let record = (|| {
                            Some(SessionRecord {
                                username,
                                role: role.parse().ok()?,
                                created_at: created.parse().ok()?,
                                expires_at: expires.parse().ok()?,
                                last_seen_at: seen.parse().ok()?,
                            })
                        })();
                        if let (Ok(hash), Some(record)) = (TokenHash::try_from(hash), record) {
                            sessions.insert(hash, record);
                        }
                    }
                }
                transaction.commit()?;
                Ok((salt, sessions))
            })
            .await?;
        let (writer, commands) = mpsc::unbounded_channel();
        tokio::spawn(run_writer(database, commands));
        Ok(Self::with(sessions, ttl, salt, Some(writer)))
    }

    /// Lifetime given to new and refreshed sessions.
    pub fn ttl(&self) -> Duration {
        Duration::from_millis(self.inner.ttl_ms.load(Ordering::Relaxed))
    }

    pub fn set_ttl(&self, ttl: Duration) {
        self.inner.ttl_ms.store(
            u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    fn send(&self, write: Write) {
        if let Some(writer) = &self.inner.writer {
            let _ = writer.send((write, None));
        }
    }

    // Enqueue synchronously so callers can order the write against reset under the lock.
    fn send_and_wait(&self, write: Write) -> impl Future<Output = anyhow::Result<()>> {
        let wait = self.inner.writer.as_ref().map(|writer| {
            let (done, wait) = oneshot::channel();
            let _ = writer.send((write, Some(done)));
            wait
        });
        async move {
            match wait {
                Some(wait) => wait
                    .await
                    .map_err(|_| anyhow::anyhow!("sessions database writer stopped"))?,
                None => Ok(()),
            }
        }
    }

    pub(super) fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Relaxed)
    }

    /// Creates a session and returns its token.
    pub async fn create(&self, username: &str, role: Role) -> anyhow::Result<String> {
        self.create_at(username, role, Timestamp::now(), self.generation())
            .await?
            .ok_or_else(|| anyhow::anyhow!("credentials changed during session creation"))
    }

    pub(super) async fn create_at(
        &self,
        username: &str,
        role: Role,
        now: Timestamp,
        generation: u64,
    ) -> anyhow::Result<Option<String>> {
        let raw: [u8; TOKEN_BYTES] = crate::random();
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let hash: TokenHash = Sha256::digest(raw).into();
        let record = SessionRecord {
            username: username.to_owned(),
            role,
            created_at: now,
            expires_at: now + self.ttl(),
            last_seen_at: now,
        };
        let written = {
            let _sessions = self.inner.sessions.reading();
            if generation != self.generation() {
                return Ok(None);
            }
            self.send_and_wait(Write::Insert(hash, record.clone()))
        };
        written.await?;
        let mut sessions = self.inner.sessions.writing();
        if generation != self.generation() {
            return Ok(None);
        }
        sessions.insert(hash, record);
        Ok(Some(token))
    }

    /// The unexpired session for `token`, without refreshing it.
    pub fn lookup(&self, token: &str) -> Option<SessionRecord> {
        self.lookup_at(token, Timestamp::now())
    }

    fn lookup_at(&self, token: &str, now: Timestamp) -> Option<SessionRecord> {
        let hash = hash_token(token)?;
        let record = self.inner.sessions.reading().get(&hash).cloned()?;
        if record.expires_at > now {
            return Some(record);
        }
        if self.inner.sessions.writing().remove(&hash).is_some() {
            self.send(Write::Delete(hash));
        }
        None
    }

    /// Returns true when the session was extended and the cookie needs to be re-sent.
    pub fn touch(&self, token: &str) -> bool {
        self.touch_at(token, Timestamp::now())
    }

    fn touch_at(&self, token: &str, now: Timestamp) -> bool {
        let Some(hash) = hash_token(token) else {
            return false;
        };
        let ttl = self.ttl();
        let cutoff = now - REFRESH_INTERVAL.min(ttl / 2);
        let due = |record: &SessionRecord| record.expires_at > now && record.last_seen_at <= cutoff;
        if !self.inner.sessions.reading().get(&hash).is_some_and(due) {
            return false;
        }
        let expires_at = now + ttl;
        {
            let mut sessions = self.inner.sessions.writing();
            let Some(record) = sessions.get_mut(&hash).filter(|record| due(record)) else {
                return false;
            };
            record.expires_at = expires_at;
            record.last_seen_at = now;
        }
        self.send(Write::Touch {
            hash,
            expires_at,
            last_seen_at: now,
        });
        true
    }

    /// Deletes the session for `token`, if any.
    pub async fn remove(&self, token: &str) -> anyhow::Result<()> {
        let Some(hash) = hash_token(token) else {
            return Ok(());
        };
        if self.inner.sessions.writing().remove(&hash).is_some() {
            self.send_and_wait(Write::Delete(hash)).await?;
        }
        Ok(())
    }

    /// Invalidates every session because the web credentials changed.
    pub fn reset(&self, username: &str, password: &str) {
        let count = {
            let mut sessions = self.inner.sessions.writing();
            let count = sessions.len();
            sessions.clear();
            self.inner.generation.fetch_add(1, Ordering::Relaxed);
            self.send(Write::Reset(fingerprint(
                &self.inner.salt,
                username,
                password,
            )));
            count
        };
        if count > 0 {
            tracing::info!(count, "web credentials changed; signed out every session");
        }
    }

    /// Removes expired sessions; returns how many were removed from memory.
    fn prune(&self, now: Timestamp) -> usize {
        let removed = {
            let mut sessions = self.inner.sessions.writing();
            let before = sessions.len();
            sessions.retain(|_, record| record.expires_at > now);
            before - sessions.len()
        };
        self.send(Write::Prune(now));
        removed
    }

    /// True when no session is in memory (not even an expired one not pruned yet).
    pub fn is_empty(&self) -> bool {
        self.inner.sessions.reading().is_empty()
    }

    /// Moves a session's timestamps `by` into the past.
    #[cfg(test)]
    pub(crate) fn backdate(&self, token: &str, by: SignedDuration) {
        let hash = hash_token(token).expect("token");
        if let Some(record) = self.inner.sessions.writing().get_mut(&hash) {
            record.created_at -= by;
            record.last_seen_at -= by;
            record.expires_at -= by;
        }
    }

    /// Waits until every write queued so far reached the database.
    pub async fn flush(&self) -> anyhow::Result<()> {
        self.send_and_wait(Write::Flush).await
    }

    /// Prunes expired sessions every [`PRUNE_INTERVAL`] until `shutdown`.
    pub fn spawn_pruner(&self, shutdown: CancellationToken) {
        let store = self.clone();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(PRUNE_INTERVAL);
            while shutdown.run_until_cancelled(timer.tick()).await.is_some() {
                let removed = store.prune(Timestamp::now());
                if removed > 0 {
                    tracing::debug!(removed, "pruned expired sessions");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_hours(30 * 24);

    fn hours(n: i64) -> SignedDuration {
        SignedDuration::from_hours(n)
    }

    #[tokio::test]
    async fn create_lookup_and_remove() {
        let store = SessionStore::memory(TTL);
        let token = store.create("admin", Role::Administrator).await.unwrap();
        assert_eq!(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&token)
                .unwrap()
                .len(),
            32
        );
        let record = store.lookup(&token).unwrap();
        assert_eq!(record.username, "admin");
        assert_eq!(record.role, Role::Administrator);
        assert_eq!(record.expires_at, record.created_at + TTL);

        let other = store.create("admin", Role::Administrator).await.unwrap();
        assert_ne!(token, other);
        assert!(store.lookup("garbage").is_none());
        assert!(store.lookup("").is_none());
        let mut tampered = token.clone().into_bytes();
        tampered[0] = if tampered[0] == b'A' { b'B' } else { b'A' };
        assert!(
            store
                .lookup(std::str::from_utf8(&tampered).unwrap())
                .is_none()
        );

        store.remove(&token).await.unwrap();
        assert!(store.lookup(&token).is_none());
        assert!(store.lookup(&other).is_some());
    }

    #[tokio::test]
    async fn expiry_and_sliding_refresh() {
        let store = SessionStore::memory(Duration::from_hours(10));
        let start = Timestamp::now();
        let token = store
            .create_at("admin", Role::Administrator, start, store.generation())
            .await
            .unwrap()
            .unwrap();

        // Not due within the refresh interval.
        assert!(!store.touch_at(&token, start + SignedDuration::from_mins(59)));
        let record = store.lookup_at(&token, start).unwrap();
        assert_eq!(record.expires_at, start + hours(10));

        // Due after an hour: expiry slides from the time of use.
        assert!(store.touch_at(&token, start + hours(2)));
        let record = store.lookup_at(&token, start).unwrap();
        assert_eq!(record.last_seen_at, start + hours(2));
        assert_eq!(record.expires_at, start + hours(12));
        // Only once per interval.
        assert!(!store.touch_at(&token, start + hours(2) + SignedDuration::from_mins(30)));

        // Valid just before expiry, gone at it, and never refreshed once expired.
        assert!(store.lookup_at(&token, start + hours(11)).is_some());
        assert!(!store.touch_at(&token, start + hours(12)));
        assert!(store.lookup_at(&token, start + hours(12)).is_none());
        assert!(store.is_empty());
    }

    #[tokio::test]
    async fn short_sessions_refresh_before_expiry() {
        let ttl = Duration::from_mins(5);
        let store = SessionStore::memory(ttl);
        let token = store.create("admin", Role::Administrator).await.unwrap();
        let start = store.lookup(&token).unwrap().created_at;
        assert!(!store.touch_at(&token, start + ttl / 4));
        assert!(store.touch_at(&token, start + ttl / 2));
        assert!(store.lookup_at(&token, start + ttl).is_some());
    }

    #[tokio::test]
    async fn prune_removes_only_expired() {
        let store = SessionStore::memory(Duration::from_hours(1));
        let start = Timestamp::now();
        let old = store
            .create_at("a", Role::Administrator, start, store.generation())
            .await
            .unwrap()
            .unwrap();
        let new = store
            .create_at(
                "a",
                Role::Administrator,
                start + hours(1),
                store.generation(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(store.prune(start + hours(1)), 1);
        assert!(store.lookup_at(&old, start).is_none());
        assert!(store.lookup_at(&new, start + hours(1)).is_some());
    }

    #[tokio::test]
    async fn reset_rejects_verified_and_pending_sign_ins() {
        let (writer, mut commands) = mpsc::unbounded_channel();
        let store = SessionStore::with(HashMap::new(), TTL, [0; 16], Some(writer));
        let generation = store.generation();
        let issue = || store.create_at("admin", Role::Administrator, Timestamp::now(), generation);
        let pending = issue();
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        let (Write::Insert(..), Some(done)) = commands.try_recv().unwrap() else {
            panic!("expected a pending insert");
        };
        store.reset("admin", "new");
        done.send(Ok(())).unwrap();
        assert!(pending.await.unwrap().is_none());
        assert!(matches!(
            futures::poll!(std::pin::pin!(issue())),
            std::task::Poll::Ready(Ok(None))
        ));
        assert!(store.is_empty());
        assert!(matches!(commands.try_recv(), Ok((Write::Reset(_), None))));
        assert!(commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn persists_across_reopen_and_resets_on_credential_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");

        let store = SessionStore::open(&path, TTL, "admin", "one")
            .await
            .unwrap();
        let token = store.create("admin", Role::Administrator).await.unwrap();
        let removed = store.create("admin", Role::Administrator).await.unwrap();
        store.remove(&removed).await.unwrap();
        let start = Timestamp::now() + hours(2);
        assert!(store.touch_at(&token, start));
        store.flush().await.unwrap();
        drop(store);

        // Same credentials: the session survives, with its refreshed expiry.
        let store = SessionStore::open(&path, TTL, "admin", "one")
            .await
            .unwrap();
        let record = store.lookup(&token).unwrap();
        assert_eq!(timestamp(record.last_seen_at), timestamp(start));
        assert!(store.lookup(&removed).is_none());

        // Hot reload of the credentials signs everyone out, persistently.
        store.reset("admin", "two");
        assert!(store.lookup(&token).is_none());
        let fresh = store.create("admin", Role::Administrator).await.unwrap();
        store.flush().await.unwrap();
        drop(store);
        let store = SessionStore::open(&path, TTL, "admin", "two")
            .await
            .unwrap();
        assert!(store.lookup(&token).is_none());
        assert!(store.lookup(&fresh).is_some());
        drop(store);

        // Credentials changed while the daemon was stopped.
        let store = SessionStore::open(&path, TTL, "admin", "three")
            .await
            .unwrap();
        assert!(store.lookup(&fresh).is_none());
        assert!(store.is_empty());
    }

    #[tokio::test]
    async fn expired_sessions_are_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = SessionStore::open(&path, Duration::from_mins(5), "a", "b")
            .await
            .unwrap();
        let token = store
            .create_at(
                "a",
                Role::Administrator,
                Timestamp::now() - hours(1),
                store.generation(),
            )
            .await
            .unwrap()
            .unwrap();
        store.flush().await.unwrap();
        drop(store);
        let store = SessionStore::open(&path, Duration::from_mins(5), "a", "b")
            .await
            .unwrap();
        assert!(store.lookup(&token).is_none());
        assert!(store.is_empty());
    }
}
