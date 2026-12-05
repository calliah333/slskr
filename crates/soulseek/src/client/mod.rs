//! [`SoulseekClient`]: the public facade of the Soulseek client.
//!
//! # Conventions (apply to every method unless stated otherwise)
//!
//! * String arguments (usernames, room names, filenames, messages, interests)
//!   must not be empty or whitespace-only → [`Error::Argument`].
//! * Server and peer operations require the client to be `CONNECTED | LOGGED_IN`
//!   → otherwise [`Error::InvalidState`] (message includes the current state,
//!   e.g. `"The server connection must be connected and logged in to ... (currently: Disconnected)"`).
//! * Request/response operations wait at most 5 seconds
//!   for the response → [`Error::Timeout`].
//! * Operations without a [`CancellationToken`] are cancelled by dropping the
//!   future. Long-running operations (searches, browse, peer requests,
//!   transfers) take a token; cancellation yields [`Error::Cancelled`].
//! * Peer operations resolve the user's endpoint through the server first; an
//!   offline user (endpoint `0.0.0.0:0`) → [`Error::UserOffline`]
//!   (`"User {username} appears to be offline"`). Peer connections are
//!   attempted directly and via firewall piercing (ConnectToPeer) concurrently.
//! * Unexpected failures are wrapped in [`Error::Other`] with the operation in the
//!   message (e.g. `"Failed to connect: ..."`); `Timeout`, `Cancelled`,
//!   `UserOffline` and the documented specific errors pass through unchanged.

mod distributed;
mod peer_handler;
mod peers;
mod search;
mod server;
mod server_ops;
mod transfers;

use crate::sync::Shared as _;
use std::fmt;
use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use bytes::Bytes;
use futures::future::BoxFuture;
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite};
use tokio::sync::{broadcast, oneshot};

use crate::error::{Error, Result};
use crate::events::Event;
use crate::model::{ClientState, DistributedNetworkInfo, ServerInfo, Transfer};
use crate::net::rate::RateLimiter;
use crate::net::waiter::Waiter;
use crate::options::ClientOptions;
use crate::resolvers::Resolvers;

/// Capacity of the event broadcast channel; slower subscribers observe
/// [`broadcast::error::RecvError::Lagged`].
pub const EVENT_CHANNEL_CAPACITY: usize = 16384;

/// Readable, seekable upload source.
pub trait TransferInput: AsyncRead + AsyncSeek + Send + Unpin {}
impl<T: AsyncRead + AsyncSeek + Send + Unpin> TransferInput for T {}

/// Writable download destination.
pub trait TransferOutput: AsyncWrite + AsyncSeek + Send + Unpin {}
impl<T: AsyncWrite + AsyncSeek + Send + Unpin> TransferOutput for T {}

/// Creates the download destination; invoked once, when data is about to arrive. The
/// writer is seeked to the start offset when
/// [`TransferOptions::seek_output_stream_automatically`], and flushed and dropped on
/// completion.
pub type OutputFactory =
    Box<dyn FnOnce() -> BoxFuture<'static, Result<Box<dyn TransferOutput>>> + Send>;
/// Creates the upload source given the start offset requested by the peer;
/// invoked once, when the transfer starts. The source is seeked to the offset
/// when [`crate::options::TransferOptions::seek_input_stream_automatically`] is set.
pub type InputFactory =
    Box<dyn FnOnce(u64) -> BoxFuture<'static, Result<Box<dyn TransferInput>>> + Send>;

/// Source of an upload: a reader of `size` bytes.
pub struct UploadInput {
    pub size: u64,
    pub factory: InputFactory,
}

/// An enqueued transfer; resolves to the final transfer snapshot.
///
/// Dropping the handle does not cancel the transfer; use the
/// [`CancellationToken`](tokio_util::sync::CancellationToken) passed when enqueueing.
#[derive(Debug)]
pub struct TransferHandle {
    token: u32,
    completion: oneshot::Receiver<Result<Transfer>>,
}

impl TransferHandle {
    /// Handle for the transfer with `token` whose task sends its outcome on `completion`.
    pub(crate) fn new(token: u32, completion: oneshot::Receiver<Result<Transfer>>) -> Self {
        Self { token, completion }
    }

    /// Waits for the transfer to finish. `Ok` carries a snapshot in state
    /// `COMPLETED | SUCCEEDED`; failures carry the error that ended it.
    pub async fn wait(self) -> Result<Transfer> {
        self.completion.await.unwrap_or_else(|_| {
            Err(Error::Transfer(format!(
                "Transfer {} ended without reporting a result",
                self.token
            )))
        })
    }
}

impl IntoFuture for TransferHandle {
    type Output = Result<Transfer>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<Transfer>> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.wait())
    }
}

/// Server session state exposed through the client accessors.
#[derive(Debug, Clone)]
pub(crate) struct Session {
    pub(crate) state: ClientState,
    /// Unresolved server address of the current/last connection.
    pub(crate) address: Option<String>,
    /// Resolved server endpoint of the current/last connection.
    pub(crate) ip_endpoint: Option<SocketAddr>,
    /// Logged in username.
    pub(crate) username: Option<String>,
    pub(crate) server_info: ServerInfo,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            state: ClientState::DISCONNECTED,
            address: None,
            ip_endpoint: None,
            username: None,
            server_info: ServerInfo::default(),
        }
    }
}

/// Shared client state and runtime managers.
pub(crate) struct ClientInner {
    pub(crate) options: RwLock<ClientOptions>,
    pub(crate) resolvers: Arc<dyn Resolvers>,
    pub(crate) events: broadcast::Sender<Event>,
    pub(crate) session: RwLock<Session>,
    pub(crate) waiter: Waiter,
    pub(crate) server: server::ServerConnection,
    pub(crate) peers: peers::PeerManager,
    pub(crate) transfers: transfers::TransferManager,
    pub(crate) searches: search::SearchManager,
    pub(crate) distributed: distributed::DistributedManager,
    pub(crate) upload_limiter: RateLimiter,
    pub(crate) download_limiter: RateLimiter,
}

impl ClientInner {
    /// Sends a framed message on the logged-in server connection.
    pub(crate) async fn send_server(&self, frame: Bytes) -> Result<()> {
        self.server.logged_in_transport(self)?.send(frame).await
    }

    /// Broadcasts `event`; having no subscribers is not an error.
    pub(crate) fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// Current client state.
    pub(crate) fn state(&self) -> ClientState {
        self.session.reading().state
    }

    /// Sets the client state and raises [`Event::StateChanged`] when it changed.
    pub(crate) fn set_state(
        &self,
        state: ClientState,
        message: Option<String>,
        error: Option<Arc<Error>>,
    ) {
        let previous = {
            let mut session = self.session.writing();
            std::mem::replace(&mut session.state, state)
        };
        if previous != state {
            self.emit(Event::StateChanged {
                previous,
                state,
                message,
                error,
            });
        }
    }

    /// Errors with [`Error::InvalidState`] unless `CONNECTED | LOGGED_IN`;
    /// `action` completes "... must be connected and logged in to {action}".
    pub(crate) fn ensure_logged_in(&self, action: &str) -> Result<()> {
        let state = self.state();
        if state.is_logged_in() {
            Ok(())
        } else {
            Err(Error::InvalidState(format!(
                "The server connection must be connected and logged in to {action} (currently: {state})"
            )))
        }
    }
}

/// Errors with [`Error::Argument`] when `value` is empty or whitespace-only.
pub(crate) fn require_non_blank(value: &str, name: &str) -> Result<()> {
    if value.trim().is_empty() {
        Err(Error::Argument(format!(
            "The {name} must not be a null or empty string, or one consisting of only whitespace"
        )))
    } else {
        Ok(())
    }
}

/// Async Soulseek client. Cheap to clone; clones share the same session.
#[derive(Clone)]
pub struct SoulseekClient {
    pub(crate) inner: Arc<ClientInner>,
}

impl fmt::Debug for SoulseekClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let session = self.inner.session.reading();
        f.debug_struct("SoulseekClient")
            .field("state", &session.state)
            .field("username", &session.username)
            .field("ip_endpoint", &session.ip_endpoint)
            .finish_non_exhaustive()
    }
}

impl SoulseekClient {
    // ----------------------------------------------------------------------------
    // Construction and properties
    // ----------------------------------------------------------------------------

    /// Creates a disconnected client. Nothing is started until [`Self::connect`].
    pub fn new(options: ClientOptions, resolvers: Arc<dyn Resolvers>) -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let upload_limiter = RateLimiter::new(u64::from(options.maximum_upload_speed) * 1024);
        let download_limiter = RateLimiter::new(u64::from(options.maximum_download_speed) * 1024);
        Self {
            inner: Arc::new(ClientInner {
                options: RwLock::new(options),
                resolvers,
                events,
                session: RwLock::new(Session::default()),
                waiter: Waiter::new(),
                server: server::ServerConnection::default(),
                peers: peers::PeerManager::new(),
                transfers: transfers::TransferManager::new(),
                searches: search::SearchManager::new(),
                distributed: distributed::DistributedManager::new(),
                upload_limiter,
                download_limiter,
            }),
        }
    }

    pub(crate) fn inner(&self) -> &Arc<ClientInner> {
        &self.inner
    }

    pub(crate) fn from_inner(inner: Arc<ClientInner>) -> Self {
        Self { inner }
    }

    fn read_session<T>(&self, f: impl FnOnce(&Session) -> T) -> T {
        f(&self.inner.session.reading())
    }

    /// Subscribes to client events. Events raised before subscribing are not delivered.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    /// Current client state.
    pub fn state(&self) -> ClientState {
        self.inner.state()
    }

    /// Logged in username (kept after disconnect until the next login).
    pub fn username(&self) -> Option<String> {
        self.read_session(|s| s.username.clone())
    }

    /// Unresolved server address of the current/last connection.
    pub fn address(&self) -> Option<String> {
        self.read_session(|s| s.address.clone())
    }

    /// Resolved server endpoint of the current/last connection.
    pub fn ip_endpoint(&self) -> Option<SocketAddr> {
        self.read_session(|s| s.ip_endpoint)
    }

    /// Information sent by the server upon login.
    pub fn server_info(&self) -> ServerInfo {
        self.read_session(|s| s.server_info.clone())
    }

    /// Snapshot of the distributed network state.
    pub fn distributed_network(&self) -> DistributedNetworkInfo {
        self.inner.distributed.info()
    }

    /// Current options.
    pub fn options(&self) -> ClientOptions {
        self.inner.options.reading().clone()
    }

    /// Next token for client operations: random in `0..=i32::MAX`. Tokens authenticate
    /// connections a peer makes back to us (`PierceFirewall`), and search tokens are
    /// visible to the whole distributed network, so they must not be predictable.
    pub fn get_next_token(&self) -> u32 {
        let mut bytes = [0; 4];
        getrandom::fill(&mut bytes).expect("the operating system's random number generator");
        u32::from_le_bytes(bytes) & i32::MAX as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolvers::DefaultResolvers;

    fn client() -> SoulseekClient {
        SoulseekClient::new(ClientOptions::default(), Arc::new(DefaultResolvers))
    }

    #[test]
    fn tokens_are_random() {
        let c = client();
        assert_eq!(c.state(), ClientState::DISCONNECTED);
        assert_eq!(c.username(), None);
        let tokens: std::collections::HashSet<u32> = (0..64).map(|_| c.get_next_token()).collect();
        assert!(tokens.len() > 60, "tokens repeat: {tokens:?}");
        assert!(tokens.iter().all(|&token| token <= i32::MAX as u32));
        let mut sorted: Vec<_> = tokens.into_iter().collect();
        sorted.sort_unstable();
        assert!(
            sorted.windows(2).any(|pair| pair[1] - pair[0] > 1),
            "tokens count up"
        );
    }

    #[tokio::test]
    async fn state_changes_are_broadcast() {
        let c = client();
        let mut rx = c.subscribe();
        c.inner
            .set_state(ClientState::CONNECTING, Some("Connecting".into()), None);
        match rx.recv().await.unwrap() {
            Event::StateChanged {
                previous, state, ..
            } => {
                assert_eq!(previous, ClientState::DISCONNECTED);
                assert_eq!(state, ClientState::CONNECTING);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(c.inner.ensure_logged_in("search").is_err());
        assert!(require_non_blank(" ", "username").is_err());
    }

    #[tokio::test]
    async fn transfer_handle_reports_dropped_sender() {
        let (tx, rx) = oneshot::channel::<Result<Transfer>>();
        drop(tx);
        assert!(TransferHandle::new(1, rx).await.is_err());
    }
}
