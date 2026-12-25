//! Peer information, group policy, and `/users` endpoints.

use crate::sync::Shared as _;
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{Arc, LazyLock, RwLock},
    time::Duration,
};

use axum::{
    extract::State,
    response::{IntoResponse, Response},
};
use base64::Engine;
use serde::Deserialize;
use slskr_types::config::Config;
use slskr_types::users::{
    BrowseResponse, BrowseStatus, Directory, Endpoint, Info, Statistics, Status, UserPresence,
};
use tokio::{
    sync::{OnceCell, broadcast},
    time::Instant,
};

use crate::{
    app::{AppState, Core},
    auth::{Authenticated, RequireAdminSession, RequireReadWrite, ip::IpRange},
    http::{ApiError, ApiResult, Json, Path, Query, Routes, blocking},
};

static DEFAULT_GROUP: LazyLock<Arc<str>> = LazyLock::new(|| "default".into());
static PRIVILEGED_GROUP: LazyLock<Arc<str>> = LazyLock::new(|| "privileged".into());
static LEECHERS_GROUP: LazyLock<Arc<str>> = LazyLock::new(|| "leechers".into());
static BLACKLISTED_GROUP: LazyLock<Arc<str>> = LazyLock::new(|| "blacklisted".into());
const BROWSE_RETENTION: Duration = Duration::from_secs(5);
const INFO_RETENTION: Duration = Duration::from_secs(60);
/// How long a peer's first queue request waits for the server to say what they share.
const STATISTICS_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Cache {
    session: u64,
    next_browse: u64,
    statistics: HashMap<String, Statistics>,
    /// Uploading users whose statistics were asked for in this session.
    asked: HashMap<String, Arc<OnceCell<()>>>,
    status: HashMap<String, Status>,
    privileged: HashSet<String>,
    info: HashMap<String, (Instant, Arc<Info>)>,
    browses: HashMap<String, Browse>,
}

impl Cache {
    fn reset_session(&mut self) {
        self.session = self.session.wrapping_add(1);
        self.statistics.clear();
        self.asked.clear();
        self.status.clear();
        self.privileged.clear();
        self.info.clear();
        self.browses.clear();
    }

    fn expire(&mut self, now: Instant) {
        self.info.retain(|_, (expires, _)| now < *expires);
        self.browses.retain(|_, browse| browse.is_live(now));
    }
}

struct Browse {
    id: u64,
    progress: BrowseStatus,
    result: Option<(Instant, Arc<BrowseResponse>)>,
}

impl Browse {
    /// In progress, or finished with a result that has not expired.
    fn is_live(&self, now: Instant) -> bool {
        self.result
            .as_ref()
            .is_none_or(|(expires, _)| now < *expires)
    }
}

struct ActiveBrowse<'a> {
    cache: &'a RwLock<Cache>,
    username: &'a str,
    id: u64,
}

impl Drop for ActiveBrowse<'_> {
    fn drop(&mut self) {
        let mut cache = self.cache.writing();
        if cache
            .browses
            .get(self.username)
            .is_some_and(|b| b.id == self.id && b.result.is_none())
        {
            cache.browses.remove(self.username);
        }
    }
}

/// The blacklist and custom group members of one configuration, ready to match.
///
/// Queue checks ask for the group of every queued user on each search response, so
/// matching must not re-parse ranges or lowercase patterns per call.
struct Policy {
    config: Arc<Config>,
    /// ASCII-lowercased: names match ASCII case-insensitively.
    users: HashSet<String>,
    /// Lowercased.
    patterns: Vec<String>,
    cidrs: Vec<IpRange>,
    /// ASCII-lowercased member to group; the first group by name wins.
    members: HashMap<String, Arc<str>>,
}

impl Policy {
    fn new(config: Arc<Config>) -> Self {
        let b = &config.blacklist;
        let users = b.users.iter().map(|u| u.to_ascii_lowercase()).collect();
        let patterns = b.patterns.iter().map(|p| p.to_lowercase()).collect();
        let cidrs = b
            .cidrs
            .iter()
            .filter_map(|c| IpRange::parse(c).ok())
            .collect();
        let mut members = HashMap::new();
        for (name, group) in &config.groups.custom {
            let name: Arc<str> = name.as_str().into();
            for member in &group.members {
                members
                    .entry(member.to_ascii_lowercase())
                    .or_insert_with(|| name.clone());
            }
        }
        Self {
            config,
            users,
            patterns,
            cidrs,
            members,
        }
    }

    fn is_blacklisted(&self, username: &str, ip: Option<IpAddr>) -> bool {
        (!self.users.is_empty() && self.users.contains(&username.to_ascii_lowercase()))
            || (!self.patterns.is_empty() && {
                let username = username.to_lowercase();
                self.patterns.iter().any(|p| wildcard(p, &username))
            })
            || ip.is_some_and(|ip| self.cidrs.iter().any(|r| r.contains(ip)))
    }
}

#[derive(Clone)]
pub struct UserService {
    core: Core,
    cache: Arc<RwLock<Cache>>,
    policy: Arc<RwLock<Arc<Policy>>>,
}

impl UserService {
    pub fn new(core: &Core) -> Self {
        Self {
            core: core.clone(),
            cache: Arc::new(RwLock::new(Cache::default())),
            policy: Arc::new(RwLock::new(Arc::new(Policy::new(core.options.get())))),
        }
    }

    /// The policy of the current configuration, compiled on first use after a change.
    fn policy(&self) -> Arc<Policy> {
        let config = self.core.options.get();
        let current = self.policy.reading().clone();
        if Arc::ptr_eq(&current.config, &config) {
            return current;
        }
        let policy = Arc::new(Policy::new(config));
        *self.policy.writing() = policy.clone();
        policy
    }

    pub fn start(&self) {
        let mut events = self.core.client.subscribe();
        let service = self.clone();
        tokio::spawn(async move {
            let mut expiry =
                tokio::time::interval_at(Instant::now() + BROWSE_RETENTION, BROWSE_RETENTION);
            expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = service.core.shutdown.cancelled() => break,
                    now = expiry.tick() => service.cache.writing().expire(now),
                    event = events.recv() => match event {
                        Ok(event) => service.client_event(event),
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::debug!(skipped, "user service missed Soulseek events");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
            service.cache.writing().reset_session();
        });
    }

    fn client_event(&self, event: soulseek::Event) {
        use soulseek::Event;
        match event {
            Event::Connected | Event::Disconnected { .. } => self.cache.writing().reset_session(),
            Event::UserStatusChanged(status) => {
                let value = convert_status(&status);
                self.cache.writing().status.insert(status.username, value);
            }
            Event::UserStatisticsChanged(statistics) => {
                let value = convert_statistics(&statistics);
                self.cache
                    .writing()
                    .statistics
                    .insert(statistics.username, value);
            }
            Event::PrivilegedUserListReceived(usernames) => {
                self.cache.writing().privileged = usernames.into_iter().collect();
            }
            Event::BrowseProgressUpdated {
                username,
                bytes_transferred,
                size,
            } => {
                if let Some(browse) = self.cache.writing().browses.get_mut(&username) {
                    browse.progress.bytes_transferred = bytes_transferred;
                    browse.progress.bytes_remaining = size.saturating_sub(bytes_transferred);
                    browse.progress.size = size;
                    browse.progress.percent_complete = if size == 0 {
                        100.0
                    } else {
                        100.0 * bytes_transferred.min(size) as f64 / size as f64
                    };
                }
            }
            _ => {}
        }
    }

    /// The upload group of `username`; cheap to clone and compare.
    pub fn group(&self, username: &str) -> Arc<str> {
        let policy = self.policy();
        if policy.is_blacklisted(username, None) {
            return BLACKLISTED_GROUP.clone();
        }
        let (privileged, stats) = {
            let cache = self.cache.reading();
            (
                cache.privileged.contains(username)
                    || cache.status.get(username).is_some_and(|s| s.is_privileged),
                cache.statistics.get(username).copied(),
            )
        };
        if privileged {
            return PRIVILEGED_GROUP.clone();
        }
        if !policy.members.is_empty()
            && let Some(name) = policy.members.get(&username.to_ascii_lowercase())
        {
            return name.clone();
        }
        let leechers = &policy.config.groups.leechers;
        let leecher = stats.is_some_and(|s| {
            s.file_count < leechers.min_shared_files.unwrap_or(1)
                || s.directory_count < leechers.min_shared_directories.unwrap_or(1)
        });
        if leecher {
            LEECHERS_GROUP.clone()
        } else {
            DEFAULT_GROUP.clone()
        }
    }

    /// Learns what `username` shares, which decides between the default and the leechers
    /// group. Asks the server once per user and session; without an answer they stay in
    /// the default group.
    pub async fn learn_group(&self, username: &str) {
        if !Arc::ptr_eq(&self.group(username), &DEFAULT_GROUP) {
            return;
        }
        let asked = {
            let mut cache = self.cache.writing();
            if cache.statistics.contains_key(username) {
                return;
            }
            cache.asked.entry(username.into()).or_default().clone()
        };
        asked
            .get_or_init(|| async {
                let answer = tokio::time::timeout(STATISTICS_WAIT, self.statistics(username));
                if !matches!(answer.await, Ok(Ok(_))) {
                    tracing::debug!(username, "no statistics for an uploading user");
                }
            })
            .await;
    }

    pub fn is_blacklisted(&self, username: &str, ip: Option<IpAddr>) -> bool {
        self.policy().is_blacklisted(username, ip)
    }

    /// Applies `update` unless the server session changed since `session` was read.
    fn cache_in(&self, session: u64, update: impl FnOnce(&mut Cache)) {
        let mut cache = self.cache.writing();
        if cache.session == session {
            update(&mut cache);
        }
    }

    async fn status(&self, username: &str) -> soulseek::Result<Status> {
        let session = self.cache.reading().session;
        let remote = self.core.client.get_user_status(username).await?;
        let value = convert_status(&remote);
        self.cache_in(session, |cache| {
            cache.status.insert(remote.username, value);
        });
        Ok(value)
    }

    async fn statistics(&self, username: &str) -> soulseek::Result<Statistics> {
        let session = self.cache.reading().session;
        let remote = self.core.client.get_user_statistics(username).await?;
        let value = convert_statistics(&remote);
        self.cache_in(session, |cache| {
            cache.statistics.insert(remote.username, value);
        });
        Ok(value)
    }

    async fn info(&self, username: &str) -> soulseek::Result<Arc<Info>> {
        let session = {
            let cache = self.cache.reading();
            if let Some((expires, info)) = cache.info.get(username)
                && Instant::now() < *expires
            {
                return Ok(info.clone());
            }
            cache.session
        };
        let remote = self
            .core
            .client
            .get_user_info(username, self.core.shutdown.child_token())
            .await?;
        let value = Arc::new(Info {
            description: Some(remote.description),
            has_free_upload_slot: remote.has_free_upload_slot,
            picture: remote
                .picture
                .map(|picture| base64::engine::general_purpose::STANDARD.encode(picture)),
            queue_length: remote.queue_length,
            upload_slots: remote.upload_slots,
        });
        let expires = Instant::now() + INFO_RETENTION;
        self.cache_in(session, |cache| {
            cache.info.insert(username.into(), (expires, value.clone()));
        });
        Ok(value)
    }

    pub(crate) async fn browse_peer(&self, username: &str) -> ApiResult<Arc<BrowseResponse>> {
        let id = {
            let mut cache = self.cache.writing();
            if let Some(browse) = cache.browses.get(username) {
                match &browse.result {
                    Some((expires, response)) if Instant::now() < *expires => {
                        return Ok(response.clone());
                    }
                    None => {
                        return Err(soulseek::Error::DuplicateToken(format!(
                            "A browse of {username} is already in progress"
                        ))
                        .into());
                    }
                    _ => {}
                }
            }
            let id = cache.next_browse;
            cache.next_browse = id.wrapping_add(1);
            cache.browses.insert(
                username.into(),
                Browse {
                    id,
                    progress: BrowseStatus {
                        username: username.into(),
                        ..BrowseStatus::default()
                    },
                    result: None,
                },
            );
            id
        };
        let _active = ActiveBrowse {
            cache: &self.cache,
            username,
            id,
        };
        let remote = self
            .core
            .client
            .browse(
                username,
                Default::default(),
                self.core.shutdown.child_token(),
            )
            .await?;
        let response = blocking(move || {
            Ok(Arc::new(BrowseResponse {
                directories: remote
                    .directories
                    .into_iter()
                    .map(convert_directory)
                    .collect(),
                locked_directories: remote
                    .locked_directories
                    .into_iter()
                    .map(convert_directory)
                    .collect(),
            }))
        })
        .await?;
        let mut cache = self.cache.writing();
        if let Some(browse) = cache
            .browses
            .get_mut(username)
            .filter(|browse| browse.id == id)
        {
            // The final transport event may still be queued; its byte counts are
            // filled in by the event observer even after the result is available.
            browse.progress.percent_complete = 100.0;
            browse.result = Some((Instant::now() + BROWSE_RETENTION, response.clone()));
        }
        Ok(response)
    }

    fn browse_status(&self, username: &str) -> Option<BrowseStatus> {
        self.cache
            .reading()
            .browses
            .get(username)
            .filter(|browse| browse.is_live(Instant::now()))
            .map(|browse| browse.progress.clone())
    }
}

fn convert_status(remote: &soulseek::UserStatus) -> Status {
    Status {
        is_privileged: remote.is_privileged,
        presence: convert_presence(remote.presence),
    }
}

pub(crate) fn convert_presence(presence: soulseek::UserPresence) -> UserPresence {
    match presence {
        soulseek::UserPresence::Offline => UserPresence::Offline,
        soulseek::UserPresence::Away => UserPresence::Away,
        soulseek::UserPresence::Online => UserPresence::Online,
    }
}

pub(crate) fn convert_statistics(remote: &soulseek::UserStatistics) -> Statistics {
    Statistics {
        average_speed: remote.average_speed,
        upload_count: remote.upload_count,
        file_count: remote.file_count,
        directory_count: remote.directory_count,
    }
}

/// Matches a lowercased `pattern` against a lowercased `value`.
fn wildcard(pattern: &str, value: &str) -> bool {
    let (mut i, mut j, mut star, mut mark) = (0, 0, None, 0);
    let (p, v) = (pattern.as_bytes(), value.as_bytes());
    while j < v.len() {
        if i < p.len() && (p[i] == b'?' || p[i] == v[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == b'*' {
            star = Some(i);
            i += 1;
            mark = j;
        } else if let Some(s) = star {
            i = s + 1;
            mark += 1;
            j = mark;
        } else {
            return false;
        }
    }
    while i < p.len() && p[i] == b'*' {
        i += 1;
    }
    i == p.len()
}
pub(crate) fn convert_directory(directory: soulseek::Directory) -> Directory {
    Directory {
        name: directory.name,
        files: directory.files.into_iter().map(convert_file).collect(),
    }
}

pub(crate) fn convert_file(file: soulseek::File) -> slskr_types::users::File {
    use soulseek::FileAttributeType as Kind;
    let mut result = slskr_types::users::File {
        filename: file.filename,
        size: file.size,
        extension: file.extension,
        ..Default::default()
    };
    // Read each attribute once. As with the protocol accessors, the first
    // value wins when a peer repeats an attribute.
    for attr in file.attributes.iter().rev() {
        match attr.kind {
            Kind::BitRate => result.bit_rate = Some(attr.value),
            Kind::BitDepth => result.bit_depth = Some(attr.value),
            Kind::SampleRate => result.sample_rate = Some(attr.value),
            Kind::Duration => result.duration_ms = Some(u64::from(attr.value) * 1000),
            Kind::VariableBitRate => result.is_variable_bit_rate = Some(attr.value != 0),
            Kind::Encoder | Kind::Unknown(_) => {}
        }
    }
    result
}

pub fn routes() -> Routes {
    Routes::new()
        .post("/api/users/{username}/ban", ban_user)
        .get("/api/users/{username}/browse", browse)
        .get("/api/users/{username}/browse/status", browse_status)
        .get("/api/users/{username}/directory", directory)
        .get("/api/users/{username}/endpoint", endpoint)
        .get("/api/users/{username}/info", info)
        .get("/api/users/{username}/statistics", statistics)
        .get("/api/users/{username}/status", status)
}

async fn ban_user(
    _: RequireAdminSession,
    State(app): State<AppState>,
    Path(username): Path<String>,
) -> ApiResult<axum::http::StatusCode> {
    app.options
        .ban_user(&username)
        .await
        .map_err(crate::core_api::settings_error)?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Blacklisted peers are hidden from network lookups.
fn ensure_lookup(app: &AppState, username: &str) -> ApiResult<()> {
    if app.services.users.is_blacklisted(username, None) {
        return Err(ApiError::not_found());
    }
    Ok(())
}

async fn browse(
    _: RequireReadWrite,
    State(s): State<AppState>,
    Path(u): Path<String>,
) -> ApiResult<Response> {
    ensure_lookup(&s, &u)?;
    let response = s.services.users.browse_peer(&u).await?;
    blocking(move || Ok(Json(response.as_ref()).into_response())).await
}

async fn browse_status(
    _: Authenticated,
    State(s): State<AppState>,
    Path(u): Path<String>,
) -> ApiResult<Json<BrowseStatus>> {
    s.services
        .users
        .browse_status(&u)
        .map(Json)
        .ok_or_else(ApiError::not_found)
}

async fn info(
    _: RequireReadWrite,
    State(s): State<AppState>,
    Path(u): Path<String>,
) -> ApiResult<Response> {
    ensure_lookup(&s, &u)?;
    let response = s.services.users.info(&u).await?;
    Ok(Json(response.as_ref()).into_response())
}

async fn status(
    _: RequireReadWrite,
    State(s): State<AppState>,
    Path(u): Path<String>,
) -> ApiResult<Json<Status>> {
    ensure_lookup(&s, &u)?;
    Ok(Json(s.services.users.status(&u).await?))
}

async fn statistics(
    _: Authenticated,
    State(s): State<AppState>,
    Path(u): Path<String>,
) -> ApiResult<Json<Statistics>> {
    ensure_lookup(&s, &u)?;
    Ok(Json(s.services.users.statistics(&u).await?))
}

async fn endpoint(
    _: RequireReadWrite,
    State(s): State<AppState>,
    Path(u): Path<String>,
) -> ApiResult<Json<Endpoint>> {
    ensure_lookup(&s, &u)?;
    Ok(Json(Endpoint::from_socket_addr(
        s.core.client.get_user_endpoint(&u).await?,
    )))
}

#[derive(Deserialize)]
struct DirectoryQuery {
    path: String,
}

/// The contents of one directory of a user's shares, asked of the peer.
async fn directory(
    _: RequireReadWrite,
    State(s): State<AppState>,
    Path(u): Path<String>,
    Query(query): Query<DirectoryQuery>,
) -> ApiResult<Response> {
    if query.path.is_empty() {
        return Err(ApiError::bad_request("path must not be empty"));
    }
    ensure_lookup(&s, &u)?;
    let dirs = s
        .core
        .client
        .get_directory_contents(&u, &query.path, None, s.core.shutdown.child_token())
        .await?;
    blocking(move || {
        let directories: Vec<_> = dirs.into_iter().map(convert_directory).collect();
        Ok(Json(directories).into_response())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blacklist_glob_is_case_insensitive_and_anchored() {
        let policy = |patterns: &[&str]| {
            let mut config = Config::default();
            config.blacklist.patterns = patterns.iter().map(|p| (*p).into()).collect();
            Policy::new(Arc::new(config))
        };
        assert!(policy(&["Bad*Name?"]).is_blacklisted("BadUserName1", None));
        assert!(!policy(&["bad*name"]).is_blacklisted("prefixBadUserName", None));
    }

    #[test]
    fn policy_matches_names_ranges_and_first_custom_group() {
        let mut config = Config::default();
        config.blacklist.users = vec!["Spammer".into()];
        config.blacklist.cidrs = vec!["10.0.0.0/8".into(), "not a range".into()];
        for (name, members) in [("a_friends", ["Pal"]), ("b_others", ["pal"])] {
            let group = slskr_types::config::GroupConfig {
                members: members.iter().map(|m| (*m).into()).collect(),
                ..Default::default()
            };
            config.groups.custom.insert(name.into(), group);
        }
        let policy = Policy::new(Arc::new(config));
        assert!(policy.is_blacklisted("spammer", None));
        assert!(!policy.is_blacklisted("someone", None));
        assert!(policy.is_blacklisted("someone", Some("10.1.2.3".parse().unwrap())));
        assert!(!policy.is_blacklisted("someone", Some("11.1.2.3".parse().unwrap())));
        assert_eq!(policy.members.get("pal").map(|g| &**g), Some("a_friends"));
    }

    #[tokio::test]
    async fn an_uploading_user_who_shares_nothing_is_a_leecher() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        async fn read(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
            let mut body = vec![0; stream.read_u32_le().await.unwrap() as usize];
            stream.read_exact(&mut body).await.unwrap();
            body
        }
        async fn write(stream: &mut tokio::net::TcpStream, body: &[u8]) {
            stream.write_u32_le(body.len() as u32).await.unwrap();
            stream.write_all(body).await.unwrap();
        }
        const LOGIN: u32 = 1;
        const USER_STATISTICS: u32 = 36;

        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = format!(
            "[soulseek]\nconnect = false\nlisten_address = \"127.0.0.1\"\nlisten_port = {}",
            free.local_addr().unwrap().port()
        );
        drop(free);
        let app = crate::bootstrap::test_app(dir.path(), &config, &[])
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (asked, mut asks) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap().0;
            loop {
                let body = read(&mut stream).await;
                let code = u32::from_le_bytes(body[..4].try_into().unwrap());
                let mut reply = code.to_le_bytes().to_vec();
                match code {
                    // Success, an empty greeting, address and hash, no supporter.
                    LOGIN => reply.extend([1, 0, 0, 0, 0, 1, 0, 0, 127, 0, 0, 0, 0, 0]),
                    USER_STATISTICS => {
                        asked.send(()).unwrap();
                        reply.extend(&body[4..]);
                        // Speed, uploads, files and directories.
                        reply.extend([0; 20]);
                    }
                    _ => continue,
                }
                write(&mut stream, &reply).await;
            }
        });
        let client = &app.core.client;
        client
            .connect("127.0.0.1", port, "user", "password")
            .await
            .unwrap();
        let users = &app.services.users;
        assert_eq!(&*users.group("peer"), "default");
        tokio::join!(users.learn_group("peer"), users.learn_group("peer"));
        users.learn_group("peer").await;
        assert_eq!(&*users.group("peer"), "leechers");
        asks.recv().await.unwrap();
        assert!(asks.try_recv().is_err(), "asked once");
    }

    #[test]
    fn dropped_browse_clears_only_the_matching_active_request() {
        let cache = RwLock::new(Cache::default());
        cache.writing().browses.insert(
            "peer".into(),
            Browse {
                id: 2,
                progress: BrowseStatus::default(),
                result: None,
            },
        );
        drop(ActiveBrowse {
            cache: &cache,
            username: "peer",
            id: 1,
        });
        assert!(cache.reading().browses.contains_key("peer"));
        drop(ActiveBrowse {
            cache: &cache,
            username: "peer",
            id: 2,
        });
        assert!(cache.reading().browses.is_empty());
    }

    #[test]
    fn wire_file_conversion_preserves_known_attributes() {
        let file = convert_file(soulseek::File {
            code: 1,
            filename: "track.flac".into(),
            size: 42,
            extension: "flac".into(),
            attributes: vec![
                soulseek::FileAttribute::new(soulseek::FileAttributeType::SampleRate, 48_000),
                soulseek::FileAttribute::new(soulseek::FileAttributeType::Duration, 180),
                soulseek::FileAttribute::new(soulseek::FileAttributeType::Unknown(99), 0),
                soulseek::FileAttribute::new(soulseek::FileAttributeType::SampleRate, 96_000),
                soulseek::FileAttribute::new(soulseek::FileAttributeType::VariableBitRate, 2),
                soulseek::FileAttribute::new(soulseek::FileAttributeType::VariableBitRate, 0),
            ],
        });
        assert_eq!(file.duration_ms, Some(180_000));
        assert_eq!(file.sample_rate, Some(48_000));
        assert_eq!(file.is_variable_bit_rate, Some(true));
    }
}
