//! Peer connection establishment, cache ownership and peer requests.

use crate::sync::{Locked as _, Shared as _};
use std::collections::{HashMap, hash_map::Entry};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{SoulseekClient, peer_handler, require_non_blank};
use crate::error::{Error, Result};
use crate::events::Event;
use crate::model::{BrowseResponse, Directory, UserInfo};
use crate::net::connection::Connection;
use crate::net::message_connection::MessageConnection;
use crate::net::waiter::WaitKey;
use crate::options::{BrowseOptions, ClientOptions, ConnectionOptions, MESSAGE_TIMEOUT};
use crate::protocol::init::{PeerInit, PierceFirewall};
use crate::protocol::peer::{BrowseRequest, FolderContentsRequest, UserInfoRequest};
use crate::protocol::server::{CannotConnect, ConnectToPeerRequest, ConnectToPeerResponse};

/// How long a direct dial runs alone before the server is asked to have the
/// peer connect back. A reachable peer accepts within one round trip; asking
/// for the reverse connection as well would cost a server message and make the
/// peer open a socket that is then refused.
const INDIRECT_HEAD_START: Duration = Duration::from_secs(1);

/// How long a failed direct dial makes later dials to that user solicit the
/// reverse connection at once.
const UNREACHABLE_TTL: Duration = Duration::from_mins(30);
const UNREACHABLE_CAPACITY: usize = 4096;
const ABANDONED_TTL: Duration = Duration::from_mins(5);
const ABANDONED_CAPACITY: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Peer,
    File,
    Distributed,
}

impl Kind {
    fn code(self) -> &'static str {
        match self {
            Self::Peer => "P",
            Self::File => "F",
            Self::Distributed => "D",
        }
    }

    fn options(self, options: &ClientOptions) -> &ConnectionOptions {
        match self {
            Self::Peer => &options.peer_connection_options,
            Self::File => &options.transfer_connection_options,
            Self::Distributed => &options.distributed_connection_options,
        }
    }
}

struct Solicitation {
    id: u64,
    username: String,
    kind: Kind,
    result: oneshot::Sender<Result<Connection>>,
}

/// A solicitation that timed out, remembered for
/// [`ABANDONED_TTL`] so a reverse connection that arrives too late is logged with how
/// late it was, rather than dropped unseen.
struct Abandoned {
    username: String,
    kind: Kind,
    at: Instant,
}

/// Removes only its own entry on timeout, cancellation, or a direct win.
struct PendingSolicitation<'a> {
    manager: &'a PeerManager,
    token: u32,
    id: u64,
    /// The peer did not connect back in time; only these are remembered as abandoned.
    timed_out: bool,
}

impl Drop for PendingSolicitation<'_> {
    fn drop(&mut self) {
        let mut state = self.manager.lock();
        if state
            .solicitations
            .get(&self.token)
            .is_some_and(|entry| entry.id == self.id)
            && let Some(entry) = state.solicitations.remove(&self.token)
            && self.timed_out
        {
            state.abandon(self.token, entry);
        }
    }
}

type MessageDial = watch::Sender<Option<Result<MessageConnection>>>;

#[derive(Default)]
struct PeerSockets {
    cached: Option<MessageConnection>,
    // A replacement need not interrupt work already using the previous socket.
    uncached: Vec<MessageConnection>,
}

impl PeerSockets {
    fn cached(&self) -> Option<&MessageConnection> {
        self.cached.as_ref().filter(|conn| !conn.is_closed())
    }

    fn uncache(&mut self) {
        if let Some(conn) = self.cached.take().filter(|conn| !conn.is_closed()) {
            self.uncached.push(conn);
        }
    }
}

#[derive(Default)]
struct State {
    session: CancellationToken,
    sockets: HashMap<String, PeerSockets>,
    message_dials: HashMap<String, Arc<MessageDial>>,
    reverse_message_dials: HashMap<String, Arc<CancellationToken>>,
    solicitations: HashMap<u32, Solicitation>,
    abandoned: HashMap<u32, Abandoned>,
    next_solicitation_id: u64,
    /// Users whose last direct dial failed, until when to skip the head start.
    unreachable: HashMap<String, Instant>,
}

impl State {
    fn abandon(&mut self, token: u32, entry: Solicitation) {
        let now = Instant::now();
        if self.abandoned.len() >= ABANDONED_CAPACITY {
            self.abandoned
                .retain(|_, abandoned| now.duration_since(abandoned.at) < ABANDONED_TTL);
        }
        if self.abandoned.len() < ABANDONED_CAPACITY {
            self.abandoned.insert(
                token,
                Abandoned {
                    username: entry.username,
                    kind: entry.kind,
                    at: now,
                },
            );
        }
    }

    fn is_unreachable(&self, username: &str) -> bool {
        self.unreachable
            .get(username)
            .is_some_and(|until| *until > Instant::now())
    }

    fn set_reachable(&mut self, username: &str, reachable: bool) {
        if reachable {
            self.unreachable.remove(username);
            return;
        }
        let now = Instant::now();
        if self.unreachable.len() >= UNREACHABLE_CAPACITY {
            self.unreachable.retain(|_, until| *until > now);
            if self.unreachable.len() >= UNREACHABLE_CAPACITY {
                self.unreachable.clear();
            }
        }
        self.unreachable
            .insert(username.to_owned(), now + UNREACHABLE_TTL);
    }
}

pub(crate) struct PeerManager {
    state: Mutex<State>,
}

impl PeerManager {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.locked()
    }

    pub(crate) async fn get_message_connection(
        &self,
        client: &SoulseekClient,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<MessageConnection> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let mut result = {
            let mut state = self.lock();
            if let Some(conn) = state.sockets.get(username).and_then(PeerSockets::cached) {
                return Ok(conn.clone());
            }
            let session = state.session.clone();
            match state.message_dials.entry(username.to_owned()) {
                Entry::Occupied(dial) if dial.get().receiver_count() != 0 => dial.get().subscribe(),
                entry => {
                    let (dial, result) = watch::channel(None);
                    let dial = Arc::new(dial);
                    let username = entry.key().clone();
                    match entry {
                        Entry::Occupied(mut entry) => {
                            entry.insert(dial.clone());
                        }
                        Entry::Vacant(entry) => {
                            entry.insert(dial.clone());
                        }
                    }
                    let client = client.clone();
                    tokio::spawn(async move {
                        client
                            .inner()
                            .peers
                            .dial_message(&client, &username, &session, &dial)
                            .await;
                    });
                    result
                }
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            update = result.wait_for(Option::is_some) => {
                let update = update.map_err(|_| Error::Disconnected)?;
                match update.as_ref().expect("waited for a dial result") {
                    Ok(conn) => Ok(conn.clone()),
                    Err(error) => Err(copy_dial_error(error)),
                }
            }
        }
    }

    async fn dial_message(
        &self,
        client: &SoulseekClient,
        username: &str,
        session: &CancellationToken,
        dial: &Arc<MessageDial>,
    ) {
        let connect = async {
            let endpoint = client.get_user_endpoint(username).await?;
            self.connect(
                client,
                username,
                endpoint,
                Kind::Peer,
                client.get_next_token(),
                session,
            )
            .await
        };
        let result = tokio::select! {
            biased;
            _ = session.cancelled() => Err(Error::Disconnected),
            _ = dial.closed() => Err(Error::Cancelled),
            result = connect => result,
        };
        let mut state = self.lock();
        if !state
            .message_dials
            .get(username)
            .is_some_and(|active| Arc::ptr_eq(active, dial))
        {
            return;
        }
        match result {
            Ok(conn) if !session.is_cancelled() && dial.receiver_count() != 0 => {
                self.install_message(client, &mut state, username.to_owned(), conn, false);
            }
            result => {
                state.message_dials.remove(username);
                let _ = dial.send(Some(Err(result.err().unwrap_or(Error::Disconnected))));
            }
        }
    }

    pub(crate) async fn get_transfer_connection(
        &self,
        client: &SoulseekClient,
        username: &str,
        token: u32,
        cancel: &CancellationToken,
    ) -> Result<Connection> {
        let session = self.lock().session.clone();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            _ = session.cancelled() => Err(Error::Disconnected),
            result = async {
                let endpoint = client.get_user_endpoint(username).await?;
                self.connect(client, username, endpoint, Kind::File, token, &session).await
            } => result,
        }
    }

    pub(crate) async fn get_distributed_connection(
        &self,
        client: &SoulseekClient,
        username: &str,
        endpoint: SocketAddr,
        cancel: &CancellationToken,
    ) -> Result<Connection> {
        let session = self.lock().session.clone();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            _ = session.cancelled() => Err(Error::Disconnected),
            result = self.connect(client, username, endpoint, Kind::Distributed, client.get_next_token(), &session) => result,
        }
    }

    async fn connect(
        &self,
        client: &SoulseekClient,
        username: &str,
        endpoint: SocketAddr,
        kind: Kind,
        init_token: u32,
        session: &CancellationToken,
    ) -> Result<Connection> {
        let options = kind.options(&client.inner().options.reading()).clone();
        let init = PeerInit {
            username: client.username().ok_or(Error::Disconnected)?,
            connection_type: kind.code().into(),
            token: init_token,
        }
        .to_bytes();
        // A direct dial runs alone for a head start, unless this user's last
        // one failed; the reverse connection is solicited only after that, or
        // as soon as the direct dial fails. One rejected or unreachable path
        // must not cancel the other. Drop the losing future before sending a
        // file PeerInit, so only the winning socket can announce this token.
        let head_start = if self.lock().is_unreachable(username) {
            Duration::ZERO
        } else {
            INDIRECT_HEAD_START
        };
        let winner = {
            let direct = async {
                let mut conn = Connection::connect(endpoint, &options)
                    .await
                    .inspect_err(|_| client.inner().server.forget_endpoint(username))?;
                if kind != Kind::File {
                    conn.write_all(&init).await?;
                }
                Ok::<_, Error>(conn)
            };
            // Lazy: nothing is sent to the server until this is first polled.
            let indirect = self.solicit(
                client,
                username,
                kind,
                init_token,
                options.solicitation_timeout,
                session,
            );
            tokio::pin!(direct, indirect);
            let alone = async {
                if !head_start.is_zero() {
                    tokio::time::sleep(head_start).await;
                }
            };
            tokio::select! {
                biased;
                result = &mut direct => match result {
                    Ok(conn) => Ok((conn, true)),
                    Err(error) => indirect.await.map(|conn| (conn, false)).map_err(|indirect_error| (error, indirect_error)),
                },
                () = alone => tokio::select! {
                    result = &mut direct => match result {
                        Ok(conn) => Ok((conn, true)),
                        Err(error) => indirect.await.map(|conn| (conn, false)).map_err(|indirect_error| (error, indirect_error)),
                    },
                    result = &mut indirect => match result {
                        Ok(conn) => Ok((conn, false)),
                        Err(error) => direct.await.map(|conn| (conn, true)).map_err(|direct_error| (direct_error, error)),
                    },
                },
            }
        };
        if let Ok((_, direct)) = &winner {
            self.lock().set_reachable(username, *direct);
        }
        let (direct_error, indirect_error) = match winner {
            Ok((mut conn, direct)) => {
                if kind == Kind::File && direct {
                    conn.write_all(&init).await?;
                }
                return Ok(conn);
            }
            Err(errors) => errors,
        };
        let message = format!(
            "Failed to establish a {} connection to {username} ({endpoint}): direct: {direct_error}; indirect: {indirect_error}",
            kind.code(),
        );
        if direct_error.is_timeout() || indirect_error.is_timeout() {
            Err(Error::Timeout(message))
        } else {
            Err(Error::Connection(message))
        }
    }

    async fn solicit(
        &self,
        client: &SoulseekClient,
        username: &str,
        kind: Kind,
        init_token: u32,
        timeout: Duration,
        session: &CancellationToken,
    ) -> Result<Connection> {
        let (pending, result) = {
            let mut state = self.lock();
            if session.is_cancelled() {
                return Err(Error::Disconnected);
            }
            let token = loop {
                let token = client.get_next_token();
                if token != init_token && !state.solicitations.contains_key(&token) {
                    break token;
                }
            };
            let id = state.next_solicitation_id;
            state.next_solicitation_id = id.wrapping_add(1);
            let (send, result) = oneshot::channel();
            state.solicitations.insert(
                token,
                Solicitation {
                    id,
                    username: username.to_owned(),
                    kind,
                    result: send,
                },
            );
            (
                PendingSolicitation {
                    manager: self,
                    token,
                    id,
                    timed_out: false,
                },
                result,
            )
        };
        let mut pending = pending;
        let answered = tokio::time::timeout(timeout, async {
            client
                .inner()
                .send_server(
                    ConnectToPeerRequest {
                        token: pending.token,
                        username: username.to_owned(),
                        connection_type: kind.code().into(),
                    }
                    .to_bytes(),
                )
                .await?;
            result.await.map_err(|_| Error::Disconnected)?
        })
        .await;
        pending.timed_out = answered.is_err();
        answered.map_err(|_| {
            Error::Timeout(format!(
                "{username} did not connect back within {} s",
                timeout.as_secs()
            ))
        })?
    }

    pub(crate) async fn send_to(
        &self,
        client: &SoulseekClient,
        username: &str,
        frame: Bytes,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let conn = self
            .get_message_connection(client, username, cancel)
            .await?;
        cancellable(cancel, conn.send(frame)).await
    }

    pub(crate) fn handle_incoming_peer_init(
        &self,
        client: &SoulseekClient,
        username: String,
        _token: u32,
        conn: Connection,
    ) {
        // The init token is assigned by the peer, not one of our solicitations.
        let mut state = self.lock();
        if !client.state().is_logged_in() {
            return;
        }
        if let Some(reverse) = state.reverse_message_dials.remove(&username) {
            reverse.cancel();
        }
        self.install_message(client, &mut state, username, conn, true);
    }

    pub(crate) fn handle_pierce_firewall(
        &self,
        _client: &SoulseekClient,
        token: u32,
        conn: Connection,
    ) {
        let mut state = self.lock();
        if let Some(pending) = state.solicitations.remove(&token) {
            // The initiating operation already knows whether this is a P, F or D socket.
            let _ = pending.result.send(Ok(conn));
        } else if let Some(late) = state.abandoned.remove(&token) {
            let late_ms = late.at.elapsed().as_millis() as u64;
            if late.at.elapsed() < ABANDONED_TTL {
                tracing::debug!(
                    username = %late.username,
                    kind = late.kind.code(),
                    late_ms,
                    "peer connected back after the solicitation was given up"
                );
            }
        }
    }

    pub(crate) fn handle_cannot_connect(&self, token: u32, username: Option<String>) {
        let username = username.filter(|username| !username.is_empty());
        let pending = {
            let mut state = self.lock();
            if state.solicitations.get(&token).is_some_and(|pending| {
                username
                    .as_ref()
                    .is_none_or(|username| pending.username == *username)
            }) {
                state.solicitations.remove(&token)
            } else {
                None
            }
        };
        if let Some(pending) = pending {
            let _ = pending.result.send(Err(Error::Connection(format!(
                "{} could not connect for solicitation {token}",
                pending.username,
            ))));
        }
    }

    pub(crate) fn handle_connect_to_peer(
        &self,
        client: &SoulseekClient,
        response: ConnectToPeerResponse,
    ) {
        let kind = match response.connection_type.as_str() {
            "P" => Kind::Peer,
            "F" => Kind::File,
            "D" => Kind::Distributed,
            _ => return,
        };
        if kind == Kind::File
            && !client
                .inner()
                .transfers
                .has_download_from(&response.username)
        {
            return;
        }
        let child_scope = if kind == Kind::Distributed {
            let Some(scope) = client.inner().distributed.child_scope() else {
                return;
            };
            Some(scope)
        } else {
            None
        };
        let (session, reverse) = {
            let mut state = self.lock();
            if !client.state().is_logged_in() {
                return;
            }
            let reverse = if kind == Kind::Peer {
                if state.reverse_message_dials.contains_key(&response.username) {
                    return;
                }
                let reverse = Arc::new(state.session.child_token());
                state
                    .reverse_message_dials
                    .insert(response.username.clone(), reverse.clone());
                Some(reverse)
            } else {
                None
            };
            (state.session.clone(), reverse)
        };
        let client = client.clone();
        tokio::spawn(async move {
            client
                .inner()
                .peers
                .connect_back(&client, response, kind, session, reverse, child_scope)
                .await;
        });
    }

    async fn connect_back(
        &self,
        client: &SoulseekClient,
        response: ConnectToPeerResponse,
        kind: Kind,
        session: CancellationToken,
        reverse: Option<Arc<CancellationToken>>,
        child_scope: Option<CancellationToken>,
    ) {
        let cancel = reverse.as_deref().unwrap_or(&session);
        let options = kind.options(&client.inner().options.reading()).clone();
        let conn = cancellable(cancel, async {
            let mut conn = Connection::connect(response.endpoint().into(), &options).await?;
            conn.write_all(
                &PierceFirewall {
                    token: response.token,
                }
                .to_bytes(),
            )
            .await?;
            Ok(conn)
        });
        let conn = if let Some(scope) = &child_scope {
            tokio::select! {
                biased;
                _ = scope.cancelled() => return,
                result = conn => result,
            }
        } else {
            conn.await
        };
        let conn = if let Some(reverse) = reverse {
            let mut state = self.lock();
            if !state
                .reverse_message_dials
                .get(&response.username)
                .is_some_and(|active| Arc::ptr_eq(active, &reverse))
            {
                return;
            }
            state.reverse_message_dials.remove(&response.username);
            match conn {
                Ok(conn) => {
                    self.install_message(client, &mut state, response.username, conn, false);
                    return;
                }
                Err(error) => Err(error),
            }
        } else {
            conn
        };
        if session.is_cancelled()
            || child_scope
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            return;
        }
        match conn {
            Ok(conn) if kind == Kind::File => {
                // The first raw u32 is the transfer token, not response.token.
                client
                    .inner()
                    .transfers
                    .handle_incoming_transfer_connection(client, response.username, conn);
            }
            Ok(conn) if kind == Kind::Distributed => {
                let scope = child_scope.expect("captured reverse distributed scope");
                client.inner().distributed.handle_scoped_incoming_child(
                    client,
                    response.username,
                    conn,
                    &scope,
                );
            }
            Ok(_) => unreachable!("P connections are installed above"),
            Err(error) => {
                tracing::debug!(username = %response.username, token = response.token, %error, "Could not connect back to peer");
                let _ = cancellable(
                    &session,
                    client.inner().send_server(
                        CannotConnect {
                            token: response.token,
                            username: Some(response.username),
                        }
                        .to_bytes(),
                    ),
                )
                .await;
            }
        }
    }

    fn install_message(
        &self,
        client: &SoulseekClient,
        state: &mut State,
        username: String,
        conn: Connection,
        supersede: bool,
    ) {
        let (observer, tracking) = peer_handler::observer(client, &username);
        let (conn, incoming) = MessageConnection::spawn_observed(conn, Some(observer));
        let sockets = state.sockets.entry(username.clone()).or_default();
        if supersede || sockets.cached().is_none() {
            sockets.uncache();
            sockets.cached = Some(conn.clone());
        } else {
            sockets.uncached.push(conn.clone());
        }
        if let Some(dial) = state.message_dials.remove(&username) {
            let _ = dial.send(Some(Ok(sockets
                .cached
                .as_ref()
                .expect("installed peer socket")
                .clone())));
        }
        peer_handler::spawn(
            client,
            username,
            conn,
            incoming,
            state.session.clone(),
            tracking,
        );
    }

    pub(super) fn forget_message(&self, username: &str, id: u64) {
        let mut state = self.lock();
        if let Some(sockets) = state.sockets.get_mut(username) {
            if sockets.cached.take_if(|conn| conn.id() == id).is_none() {
                sockets.uncached.retain(|conn| conn.id() != id);
            }
            if sockets.cached.is_none() && sockets.uncached.is_empty() {
                state.sockets.remove(username);
            }
        }
    }

    fn invalidate(&self, username: &str) {
        if let Some(sockets) = self.lock().sockets.get_mut(username) {
            sockets.uncache();
        }
    }

    pub(crate) fn on_disconnected(&self) {
        let sockets = {
            let mut state = self.lock();
            state.session.cancel();
            state.session = CancellationToken::new();
            for (_, dial) in state.message_dials.drain() {
                let _ = dial.send(Some(Err(Error::Disconnected)));
            }
            state.reverse_message_dials.clear();
            state.solicitations.clear();
            std::mem::take(&mut state.sockets)
        };
        for sockets in sockets.into_values() {
            for conn in sockets.cached.into_iter().chain(sockets.uncached) {
                conn.close();
            }
        }
    }
}

impl Drop for PeerManager {
    fn drop(&mut self) {
        self.on_disconnected();
    }
}

fn copy_dial_error(error: &Error) -> Error {
    match error {
        Error::Cancelled => Error::Cancelled,
        Error::Disconnected => Error::Disconnected,
        Error::Timeout(message) => Error::Timeout(message.clone()),
        Error::Connection(message) => Error::Connection(message.clone()),
        Error::UserOffline(message) => Error::UserOffline(message.clone()),
        Error::UserEndPoint(message) => Error::UserEndPoint(message.clone()),
        Error::InvalidState(message) => Error::InvalidState(message.clone()),
        error => Error::Other(error.to_string()),
    }
}

async fn cancellable<T>(
    cancel: &CancellationToken,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::Cancelled),
        result = operation => result,
    }
}

async fn request<T: Send + 'static>(
    client: &SoulseekClient,
    username: &str,
    message: Bytes,
    key: WaitKey,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<T> {
    let conn = client
        .inner()
        .peers
        .get_message_connection(client, username, cancel)
        .await?;
    cancellable(cancel, async {
        // Keyed by user: the reply may arrive on any of the user's connections.
        let response = client.inner().waiter.wait(key, Some(timeout));
        conn.send(message).await?;
        response.await
    })
    .await
}

fn operation_error(error: Error, operation: impl FnOnce() -> String) -> Error {
    match error {
        Error::Timeout(_) | Error::Cancelled | Error::UserOffline(_) => error,
        error => Error::Other(format!("{}: {error}", operation())),
    }
}

impl SoulseekClient {
    /// Fetches the share list of `username`.
    ///
    /// Sends BrowseRequest over the peer message connection, then waits up to
    /// [`BrowseOptions::response_timeout`] for the response to start arriving (on any
    /// of the user's connections), and then until it is complete or that connection
    /// closes (bounded by the connection's inactivity timeout).
    /// [`Event::BrowseProgressUpdated`] is raised while the response is received and
    /// upon completion.
    pub async fn browse(
        &self,
        username: &str,
        options: BrowseOptions,
        cancel: CancellationToken,
    ) -> Result<BrowseResponse> {
        require_non_blank(username, "username")?;
        self.inner().ensure_logged_in("browse")?;
        let (response, size) = async {
            let conn = self
                .inner()
                .peers
                .get_message_connection(self, username, &cancel)
                .await?;
            cancellable(&cancel, async {
                let waiter = &self.inner().waiter;
                let response = waiter
                    .wait_indefinitely::<(BrowseResponse, u64)>(peer_handler::browse_key(username));
                let started =
                    waiter.wait_indefinitely::<u64>(peer_handler::browse_start_key(username));
                conn.send(BrowseRequest.to_bytes()).await?;
                let limit = options.response_timeout;
                tokio::time::timeout(limit, started).await.map_err(|_| {
                    Error::Timeout(format!(
                        "The peer did not start sending its shares within {} s",
                        limit.as_secs()
                    ))
                })??;
                response.await
            })
            .await
        }
        .await
        .map_err(|error| operation_error(error, || format!("Failed to browse user {username}")))?;
        self.inner().emit(Event::BrowseProgressUpdated {
            username: username.to_owned(),
            bytes_transferred: size,
            size,
        });
        Ok(response)
    }

    /// Fetches the contents of `directory` shared by `username` (FolderContentsRequest
    /// with `token`, generated when `None`); waits 5 s
    /// for the response keyed by user and token.
    pub async fn get_directory_contents(
        &self,
        username: &str,
        directory: &str,
        token: Option<u32>,
        cancel: CancellationToken,
    ) -> Result<Vec<Directory>> {
        require_non_blank(username, "username")?;
        require_non_blank(directory, "directory name")?;
        self.inner().ensure_logged_in("get directory contents")?;
        let token = token.unwrap_or_else(|| self.get_next_token());
        let timeout = MESSAGE_TIMEOUT;
        request(
            self,
            username,
            FolderContentsRequest {
                token,
                directory_name: directory.to_owned(),
            }
            .to_bytes(),
            peer_handler::directory_key(username, token),
            timeout,
            &cancel,
        )
        .await
        .map_err(|error| {
            operation_error(error, || {
                format!("Failed to retrieve directory contents for {directory} from {username}")
            })
        })
    }

    /// Fetches the user info of `username` (InfoRequest → InfoResponse).
    pub async fn get_user_info(
        &self,
        username: &str,
        cancel: CancellationToken,
    ) -> Result<UserInfo> {
        require_non_blank(username, "username")?;
        self.inner().ensure_logged_in("retrieve user info")?;
        let timeout = MESSAGE_TIMEOUT;
        request(
            self,
            username,
            UserInfoRequest.to_bytes(),
            peer_handler::info_key(username),
            timeout,
            &cancel,
        )
        .await
        .map_err(|error| {
            operation_error(error, || {
                format!("Failed to retrieve information for user {username}")
            })
        })
    }

    /// Establishes (or reuses) a peer message connection to `username`;
    /// `invalidate_cache` drops a cached connection first.
    pub async fn connect_to_user(
        &self,
        username: &str,
        invalidate_cache: bool,
        cancel: CancellationToken,
    ) -> Result<()> {
        require_non_blank(username, "username")?;
        self.inner().ensure_logged_in("connect to a user")?;
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let peers = &self.inner().peers;
        if invalidate_cache {
            peers.invalidate(username);
        }
        peers
            .get_message_connection(self, username, &cancel)
            .await
            .map(|_| ())
            .map_err(|error| {
                operation_error(error, || format!("Failed to connect to user {username}"))
            })
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::sync::Arc;

    use futures::future::{BoxFuture, ready};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;

    use super::*;
    use crate::model::{ClientState, File};
    use crate::net::connection::MAX_UNREQUESTED_BODY_LEN;
    use crate::net::test_support::{FakeServer, read_frame, write_frame};
    use crate::protocol::codes::PeerCode;
    use crate::protocol::peer::{
        FolderContentsResponse, PeerIncoming, PlaceInQueueRequest, QueueDownloadRequest,
        UserInfoRequest,
    };
    use crate::resolvers::Resolvers;

    struct TestResolvers;

    impl Resolvers for TestResolvers {
        fn directory_contents(
            &self,
            username: String,
            endpoint: SocketAddr,
            token: u32,
            directory: String,
        ) -> BoxFuture<'static, Result<Vec<Directory>>> {
            assert_eq!(username, "peer");
            assert!(endpoint.ip().is_loopback() && endpoint.port() != 0);
            assert_eq!(token, 7);
            Box::pin(ready(Ok(vec![Directory {
                name: directory,
                files: vec![],
            }])))
        }
    }

    fn logged_in_client() -> SoulseekClient {
        let client = SoulseekClient::new(ClientOptions::default(), Arc::new(TestResolvers));
        client
            .inner()
            .set_state(ClientState::CONNECTED | ClientState::LOGGED_IN, None, None);
        client
    }

    async fn install_peer(client: &SoulseekClient) -> TcpStream {
        install_peer_with(client, &ConnectionOptions::default()).await
    }

    async fn install_peer_with(client: &SoulseekClient, options: &ConnectionOptions) -> TcpStream {
        let listener = FakeServer::bind().await;
        let remote = TcpStream::connect(listener.addr()).await.unwrap();
        let accepted = listener.accept().await;
        let endpoint = accepted.peer_addr().unwrap();
        let conn = Connection::from_accepted(accepted, endpoint, options);
        client
            .inner()
            .peers
            .handle_incoming_peer_init(client, "peer".into(), 0, conn);
        remote
    }

    #[tokio::test]
    async fn a_burst_of_queue_requests_is_answered_in_order() {
        /// Takes longer for every other file.
        #[derive(Default)]
        struct Queue(Arc<std::sync::Mutex<Vec<String>>>);

        impl Resolvers for Queue {
            fn enqueue_download(
                &self,
                _: String,
                _: SocketAddr,
                filename: String,
            ) -> BoxFuture<'static, Result<()>> {
                let queue = self.0.clone();
                Box::pin(async move {
                    if filename.ends_with(['0', '2', '4', '6', '8']) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    queue.lock().unwrap().push(filename);
                    Ok(())
                })
            }

            fn place_in_queue(
                &self,
                _: String,
                _: SocketAddr,
                filename: String,
            ) -> BoxFuture<'static, Option<u32>> {
                let queue = self.0.lock().unwrap();
                let place = queue.iter().position(|queued| *queued == filename);
                Box::pin(ready(place.map(|place| place as u32)))
            }
        }

        let client = SoulseekClient::new(ClientOptions::default(), Arc::new(Queue::default()));
        client
            .inner()
            .set_state(ClientState::CONNECTED | ClientState::LOGGED_IN, None, None);
        // More requests than frames may wait to be written.
        let options = ConnectionOptions {
            write_queue_size: 10,
            ..ConnectionOptions::default()
        };
        let mut peer = install_peer_with(&client, &options).await;
        let files: Vec<_> = (0..100).map(|n| format!("album\\{n}")).collect();
        let enqueue = files.iter().map(|filename| {
            QueueDownloadRequest {
                filename: filename.clone(),
            }
            .to_bytes()
        });
        let places = files.iter().map(|filename| {
            PlaceInQueueRequest {
                filename: filename.clone(),
            }
            .to_bytes()
        });
        let burst: Vec<u8> = enqueue.chain(places).flatten().collect();
        peer.write_all(&burst).await.unwrap();
        let replies = async {
            for (n, filename) in files.iter().enumerate().chain(files.iter().enumerate()) {
                let reply = PeerIncoming::decode(read_frame(&mut peer).await).unwrap();
                assert_matches!(reply, PeerIncoming::PlaceInQueueResponse(place)
                    if place.filename == *filename && place.place_in_queue as usize == n);
            }
        };
        tokio::time::timeout(Duration::from_secs(5), replies)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn large_answers_nobody_asked_for_are_skipped() {
        let client = logged_in_client();
        let mut peer = install_peer(&client).await;
        let mut answer = vec![0; MAX_UNREQUESTED_BODY_LEN + 1];
        for code in [
            PeerCode::BrowseResponse,
            PeerCode::SearchResponse,
            PeerCode::InfoResponse,
            PeerCode::FolderContentsResponse,
            PeerCode::QueueDownload,
        ] {
            answer[..4].copy_from_slice(&(code as u32).to_le_bytes());
            assert!(!peer_handler::awaited(client.inner(), "peer", code as u32));
            write_frame(&mut peer, &answer).await;
        }
        // The connection still works, and an answer someone waits for is read in full.
        write_frame(&mut peer, &UserInfoRequest.to_bytes()[4..]).await;
        assert_matches!(
            PeerIncoming::decode(read_frame(&mut peer).await).unwrap(),
            PeerIncoming::InfoResponse(_)
        );
        let info = UserInfo {
            description: "x".repeat(MAX_UNREQUESTED_BODY_LEN),
            ..UserInfo::default()
        };
        let request = async {
            assert_matches!(
                PeerIncoming::decode(read_frame(&mut peer).await).unwrap(),
                PeerIncoming::InfoRequest(_)
            );
            write_frame(&mut peer, &info.to_bytes()[4..]).await;
        };
        let (received, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                client.get_user_info("peer", CancellationToken::new()),
                request
            )
        })
        .await
        .unwrap();
        assert_eq!(received.unwrap(), info);
        let _waiting = client
            .inner()
            .waiter
            .wait_indefinitely::<Vec<Directory>>(peer_handler::directory_key("peer", 7));
        let code = PeerCode::FolderContentsResponse as u32;
        assert!(peer_handler::awaited(client.inner(), "peer", code));
        assert!(!peer_handler::awaited(client.inner(), "other", code));
    }

    #[tokio::test]
    async fn browse_round_trip_reports_completed_frame() {
        let client = logged_in_client();
        let mut peer = install_peer(&client).await;
        let mut events = client.subscribe();
        let response = BrowseResponse {
            directories: vec![Directory {
                name: "shared".into(),
                files: vec![],
            }],
            ..BrowseResponse::default()
        };
        let body = response.to_bytes().slice(4..);
        let exchange = async {
            let request = async {
                assert_matches!(
                    PeerIncoming::decode(read_frame(&mut peer).await).unwrap(),
                    PeerIncoming::BrowseRequest(_)
                );
                write_frame(&mut peer, &body).await;
            };
            let browse = client.browse("peer", BrowseOptions::default(), CancellationToken::new());
            let (actual, ()) = tokio::join!(browse, request);
            assert_eq!(actual.unwrap(), response);
            // Partial progress may precede completion if the frame arrives in pieces.
            loop {
                let Event::BrowseProgressUpdated {
                    username,
                    bytes_transferred,
                    size,
                } = events.recv().await.unwrap()
                else {
                    panic!("expected browse progress");
                };
                assert_eq!(username, "peer");
                assert_eq!(size, body.len() as u64);
                if bytes_transferred == size {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(2), exchange)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn browse_decodes_a_large_response_off_the_async_workers() {
        let client = logged_in_client();
        let mut peer = install_peer(&client).await;
        // Distinct names keep the compressed frame above the blocking-decode threshold.
        let response = BrowseResponse {
            directories: (0..20_000u64)
                .map(|n| Directory {
                    name: format!("shared\\{:x}", n.wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                    files: vec![File {
                        code: 1,
                        filename: format!("{:x}.flac", n.wrapping_mul(0xC2B2_AE3D_27D4_EB4F)),
                        size: n * 7919,
                        extension: "flac".into(),
                        attributes: vec![],
                    }],
                })
                .collect(),
            ..BrowseResponse::default()
        };
        let body = response.to_bytes().slice(4..);
        assert!(body.len() as u64 > peer_handler::BLOCKING_DECODE_LEN);
        let exchange = async {
            let request = async {
                read_frame(&mut peer).await;
                write_frame(&mut peer, &body).await;
            };
            let browse = client.browse("peer", BrowseOptions::default(), CancellationToken::new());
            let (actual, ()) = tokio::join!(browse, request);
            assert_eq!(actual.unwrap(), response);
        };
        tokio::time::timeout(Duration::from_secs(10), exchange)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn browse_requests_are_answered_with_the_resolved_shares() {
        let client = logged_in_client();
        let mut peer = install_peer(&client).await;
        write_frame(&mut peer, &BrowseRequest.to_bytes()[4..]).await;
        let reply = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut peer))
            .await
            .unwrap();
        let PeerIncoming::BrowseResponse(response) = PeerIncoming::decode(reply).unwrap() else {
            panic!("expected a browse response");
        };
        assert_eq!(response, BrowseResponse::default());
    }

    fn large_browse_body() -> Bytes {
        let response = BrowseResponse {
            directories: (0..64)
                .map(|n| Directory {
                    name: format!("shared\\{n:04}-{}", "x".repeat(200)),
                    files: vec![],
                })
                .collect(),
            ..BrowseResponse::default()
        };
        response.to_bytes().slice(4..)
    }

    #[tokio::test]
    async fn reply_on_another_socket_from_the_same_user_completes_the_request() {
        let client = logged_in_client();
        let mut old = install_peer(&client).await;
        let mut current = install_peer(&client).await;
        let exchange = async {
            // The superseded socket still answers requests it receives.
            let request = FolderContentsRequest {
                token: 7,
                directory_name: "requested".into(),
            }
            .to_bytes();
            write_frame(&mut old, &request[4..]).await;
            let reply = PeerIncoming::decode(read_frame(&mut old).await).unwrap();
            assert!(
                matches!(reply, PeerIncoming::FolderContentsResponse(response)
                if response.token == 7 && response.directory_name == "requested"
                    && response.directories[0].name == "requested")
            );

            // Upstream keys responses by username (and token): a reply on any of the
            // user's sockets completes a request sent on the cached one.
            let remote = async {
                let PeerIncoming::FolderContentsRequest(request) =
                    PeerIncoming::decode(read_frame(&mut current).await).unwrap()
                else {
                    panic!("expected FolderContentsRequest on the cached socket");
                };
                assert_eq!(request.token, 9);
                let wrong_token = FolderContentsResponse {
                    token: 8,
                    directory_name: "requested".into(),
                    directories: vec![Directory {
                        name: "wrong".into(),
                        files: vec![],
                    }],
                }
                .to_bytes();
                write_frame(&mut old, &wrong_token[4..]).await;
                let response = FolderContentsResponse {
                    token: 9,
                    directory_name: "requested".into(),
                    directories: vec![Directory {
                        name: "right".into(),
                        files: vec![],
                    }],
                }
                .to_bytes();
                write_frame(&mut old, &response[4..]).await;
            };
            let request = client.get_directory_contents(
                "peer",
                "requested",
                Some(9),
                CancellationToken::new(),
            );
            let (directories, ()) = tokio::join!(request, remote);
            assert_eq!(directories.unwrap()[0].name, "right");

            let remote = async {
                assert_matches!(
                    PeerIncoming::decode(read_frame(&mut current).await).unwrap(),
                    PeerIncoming::InfoRequest(_)
                );
                let info = UserInfo {
                    description: "other socket".into(),
                    ..UserInfo::default()
                };
                write_frame(&mut old, &info.to_bytes()[4..]).await;
            };
            let (info, ()) = tokio::join!(
                client.get_user_info("peer", CancellationToken::new()),
                remote
            );
            assert_eq!(info.unwrap().description, "other socket");
        };
        tokio::time::timeout(Duration::from_secs(2), exchange)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn browse_timeout_bounds_only_the_start_of_a_slow_response() {
        let client = logged_in_client();
        let mut old = install_peer(&client).await;
        let mut current = install_peer(&client).await;
        let mut events = client.subscribe();
        let body = large_browse_body();
        let exchange = async {
            let remote = async {
                assert_matches!(
                    PeerIncoming::decode(read_frame(&mut current).await).unwrap(),
                    PeerIncoming::BrowseRequest(_)
                );
                // Answer on the other socket, and keep streaming past the response timeout.
                old.write_u32_le(body.len() as u32).await.unwrap();
                old.write_all(&body[..16]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(300)).await;
                old.write_all(&body[16..]).await.unwrap();
            };
            let options = BrowseOptions {
                response_timeout: Duration::from_millis(100),
            };
            let (response, ()) = tokio::join!(
                client.browse("peer", options, CancellationToken::new()),
                remote
            );
            assert_eq!(response.unwrap().directories.len(), 64);
            let size = body.len() as u64;
            assert!(
                matches!(events.recv().await.unwrap(), Event::BrowseProgressUpdated {
                bytes_transferred, size: total, ..
            } if bytes_transferred < size && total == size)
            );
            loop {
                if let Event::BrowseProgressUpdated {
                    bytes_transferred, ..
                } = events.recv().await.unwrap()
                    && bytes_transferred == size
                {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(2), exchange)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn browse_fails_when_the_response_connection_closes_mid_frame() {
        let client = logged_in_client();
        let mut peer = install_peer(&client).await;
        let body = large_browse_body();
        let exchange = async {
            let remote = async {
                assert_matches!(
                    PeerIncoming::decode(read_frame(&mut peer).await).unwrap(),
                    PeerIncoming::BrowseRequest(_)
                );
                peer.write_u32_le(body.len() as u32).await.unwrap();
                peer.write_all(&body[..16]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                drop(peer);
            };
            let (response, ()) = tokio::join!(
                client.browse("peer", BrowseOptions::default(), CancellationToken::new()),
                remote
            );
            assert!(
                matches!(response, Err(Error::Other(message)) if message.contains("closed while receiving"))
            );
        };
        tokio::time::timeout(Duration::from_secs(2), exchange)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn browse_times_out_when_no_response_starts() {
        let client = logged_in_client();
        let mut peer = install_peer(&client).await;
        let exchange = async {
            let remote = async {
                read_frame(&mut peer).await;
            };
            let options = BrowseOptions {
                response_timeout: Duration::from_millis(50),
            };
            let (response, ()) = tokio::join!(
                client.browse("peer", options, CancellationToken::new()),
                remote
            );
            assert_matches!(response, Err(Error::Timeout(_)));
        };
        tokio::time::timeout(Duration::from_secs(2), exchange)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod dial_tests {
    use std::assert_matches;
    use std::net::Ipv4Addr;
    use std::sync::Arc;

    use bytes::Buf;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;

    use super::*;
    use crate::net::test_support::{FakeServer, read_frame};
    use crate::protocol::MessageBuilder;
    use crate::protocol::codes::ServerCode;
    use crate::protocol::init::InitIncoming;
    use crate::resolvers::DefaultResolvers;

    async fn logged_in() -> (SoulseekClient, TcpStream) {
        let client = SoulseekClient::new(
            ClientOptions {
                enable_listener: false,
                enable_distributed_network: false,
                ..ClientOptions::default()
            },
            Arc::new(DefaultResolvers),
        );
        let server = FakeServer::bind().await;
        let (login, stream) = tokio::join!(
            client.connect("127.0.0.1", server.addr().port(), "local", "password"),
            async {
                let mut stream = server.accept().await;
                read_frame(&mut stream).await;
                read_frame(&mut stream).await;
                let login = MessageBuilder::new()
                    .code_u32(ServerCode::Login as u32)
                    .bool(true)
                    .string("")
                    .ip(Ipv4Addr::LOCALHOST)
                    .string("")
                    .bool(false)
                    .build();
                stream.write_all(&login).await.unwrap();
                stream
            },
        );
        login.unwrap();
        (client, stream)
    }

    /// Answers the client's address request for `remote` with `port`.
    async fn answer_address(server: &mut TcpStream, port: u16) {
        loop {
            let mut frame = read_frame(server).await;
            if frame.get_u32_le() == ServerCode::GetPeerAddress as u32 {
                break;
            }
        }
        let address = MessageBuilder::new()
            .code_u32(ServerCode::GetPeerAddress as u32)
            .string("remote")
            .ip(Ipv4Addr::LOCALHOST)
            .u32(u32::from(port))
            .build();
        server.write_all(&address).await.unwrap();
    }

    async fn solicitation_token(server: &mut TcpStream) -> Option<u32> {
        loop {
            let mut frame = tokio::time::timeout(Duration::from_millis(200), read_frame(server))
                .await
                .ok()?;
            if frame.get_u32_le() == ServerCode::ConnectToPeer as u32 {
                return Some(frame.get_u32_le());
            }
        }
    }

    #[tokio::test]
    async fn reachable_peer_is_not_solicited_through_the_server() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (client, mut server) = logged_in().await;
            let peer = FakeServer::bind().await;
            let dial = client.connect_to_user("remote", false, CancellationToken::new());
            let remote = async {
                answer_address(&mut server, peer.addr().port()).await;
                let mut socket = peer.accept().await;
                assert_matches!(
                    InitIncoming::decode(read_frame(&mut socket).await).unwrap(),
                    InitIncoming::PeerInit(init) if init.connection_type == "P"
                );
                socket
            };
            let (result, _socket) = tokio::join!(dial, remote);
            result.unwrap();
            assert_eq!(solicitation_token(&mut server).await, None);
            assert!(!client.inner().peers.lock().is_unreachable("remote"));
            assert!(client.inner().server.cached_endpoint("remote").is_some());
        })
        .await
        .unwrap();
    }

    #[test]
    fn only_timed_out_solicitations_are_remembered_for_late_answers() {
        let manager = PeerManager::new();
        for (token, timed_out) in [(7, true), (8, false)] {
            let (result, _) = oneshot::channel();
            manager.lock().solicitations.insert(
                token,
                Solicitation {
                    id: 1,
                    username: "remote".into(),
                    kind: Kind::File,
                    result,
                },
            );
            drop(PendingSolicitation {
                manager: &manager,
                token,
                id: 1,
                timed_out,
            });
        }
        let state = manager.lock();
        assert!(state.solicitations.is_empty());
        assert_eq!(state.abandoned.keys().collect::<Vec<_>>(), [&7]);
    }

    #[tokio::test]
    async fn refused_direct_dial_solicits_at_once_and_is_remembered() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (client, mut server) = logged_in().await;
            let closed = FakeServer::bind().await;
            let port = closed.addr().port();
            drop(closed);
            let dial = client.connect_to_user("remote", false, CancellationToken::new());
            let remote = async {
                answer_address(&mut server, port).await;
                let started = Instant::now();
                let token = solicitation_token(&mut server).await.expect("solicited");
                assert!(started.elapsed() < INDIRECT_HEAD_START);
                let listener = FakeServer::bind().await;
                let (_outgoing, accepted) =
                    tokio::join!(TcpStream::connect(listener.addr()), listener.accept());
                let remote = accepted.peer_addr().unwrap();
                let conn =
                    Connection::from_accepted(accepted, remote, &ConnectionOptions::default());
                client
                    .inner()
                    .peers
                    .handle_pierce_firewall(&client, token, conn);
            };
            let (result, ()) = tokio::join!(dial, remote);
            result.unwrap();
            assert!(client.inner().peers.lock().is_unreachable("remote"));
            assert!(
                client.inner().server.cached_endpoint("remote").is_none(),
                "an unreachable address is asked for again"
            );
        })
        .await
        .unwrap();
    }
}
