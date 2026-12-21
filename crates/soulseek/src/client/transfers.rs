//! Transfer negotiation on P connections and handoff to raw F connections.

use crate::sync::{Locked as _, Shared as _};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime};

use tokio::sync::{Semaphore, SemaphorePermit, mpsc, oneshot};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use super::{OutputFactory, SoulseekClient, TransferHandle, UploadInput, require_non_blank};
use crate::error::{Error, Result};
use crate::events::Event;
use crate::model::{Transfer, TransferDirection as Direction, TransferState as State};
use crate::net::connection::Connection;
use crate::net::message_connection::MessageConnection;
use crate::net::waiter::WaitKey;
use crate::options::{MESSAGE_TIMEOUT, TransferOptions};
use crate::protocol::peer::{
    PeerIncoming, PlaceInQueueRequest, PlaceInQueueResponse, TransferRequest, TransferResponse,
    UploadDenied, UploadFailed,
};

mod stream;
#[cfg(test)]
mod tests;

pub(crate) struct TransferManager {
    registry: Mutex<Registry>,
    download_slots: OnceLock<Semaphore>,
    upload_slots: OnceLock<Semaphore>,
}

#[derive(Default)]
struct Registry {
    session: CancellationToken,
    active: HashMap<u32, Pending>,
    /// Tokens in `active` by username, so peer messages need not scan every transfer.
    by_user: HashMap<String, Vec<u32>>,
}

impl Registry {
    fn insert(&mut self, token: u32, pending: Pending) {
        self.by_user
            .entry(pending.username.clone())
            .or_default()
            .push(token);
        if let Some(old) = self.active.insert(token, pending) {
            self.unindex(token, &old.username);
        }
    }

    fn remove(&mut self, token: u32) {
        if let Some(old) = self.active.remove(&token) {
            self.unindex(token, &old.username);
        }
    }

    fn unindex(&mut self, token: u32, username: &str) {
        if let Some(tokens) = self.by_user.get_mut(username)
            && let Some(index) = tokens.iter().position(|&t| t == token)
        {
            tokens.swap_remove(index);
            if tokens.is_empty() {
                self.by_user.remove(username);
            }
        }
    }

    /// Active transfers with `username`.
    fn user<'a>(&'a self, username: &str) -> impl Iterator<Item = &'a Pending> + 'a {
        self.by_user
            .get(username)
            .into_iter()
            .flatten()
            .filter_map(|token| self.active.get(token))
    }

    /// The first active transfer with `username` that matches `predicate`.
    fn find_user_mut(
        &mut self,
        username: &str,
        mut predicate: impl FnMut(&Pending) -> bool,
    ) -> Option<&mut Pending> {
        let token = *self
            .by_user
            .get(username)?
            .iter()
            .find(|token| self.active.get(token).is_some_and(&mut predicate))?;
        self.active.get_mut(&token)
    }

    /// The first `Some` that `f` returns for an active transfer with `username`.
    fn find_map_user<T>(
        &mut self,
        username: &str,
        mut f: impl FnMut(&mut Pending) -> Option<T>,
    ) -> Option<T> {
        let Self {
            active, by_user, ..
        } = self;
        by_user
            .get(username)?
            .iter()
            .find_map(|token| active.get_mut(token).and_then(&mut f))
    }
}

struct Pending {
    direction: Direction,
    username: String,
    filename: String,
    session: CancellationToken,
    response: Option<oneshot::Sender<TransferResponse>>,
    offer: Option<oneshot::Sender<TransferRequest>>,
    failure: Option<oneshot::Sender<Error>>,
    remote_token: Option<u32>,
    incoming: Option<oneshot::Sender<Connection>>,
}

impl TransferManager {
    pub(crate) fn new() -> Self {
        Self {
            registry: Mutex::new(Registry::default()),
            download_slots: OnceLock::new(),
            upload_slots: OnceLock::new(),
        }
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.locked()
    }

    pub(crate) fn on_disconnected(&self) {
        std::mem::take(&mut self.registry().session).cancel();
    }

    /// Whether a download from `username` is active, so a solicited F connection is expected.
    pub(crate) fn has_download_from(&self, username: &str) -> bool {
        self.registry()
            .user(username)
            .any(|entry| entry.direction == Direction::Download && !entry.session.is_cancelled())
    }

    /// Handles both a direct F PeerInit and the reverse socket after PierceFirewall.
    /// The raw token following init is distinct from a firewall solicitation token.
    pub(crate) fn handle_incoming_transfer_connection(
        &self,
        client: &SoulseekClient,
        username: String,
        mut conn: Connection,
    ) {
        let session = {
            let registry = self.registry();
            if !registry
                .user(&username)
                .any(|entry| entry.incoming.is_some() && !entry.session.is_cancelled())
            {
                return;
            }
            registry.session.clone()
        };
        let read_timeout = client
            .inner
            .options
            .reading()
            .transfer_connection_options
            .inactivity_timeout;
        let client = client.clone();
        tokio::spawn(async move {
            let mut bytes = [0; 4];
            let read = async {
                match read_timeout {
                    Some(limit) => {
                        timeout(limit, conn.read_exact(&mut bytes))
                            .await
                            .map_err(|_| {
                                Error::Timeout(format!(
                                    "The peer sent no transfer token within {} s",
                                    limit.as_secs()
                                ))
                            })?
                    }
                    None => conn.read_exact(&mut bytes).await,
                }
            };
            // A read finishing after cancellation is dropped by the check below.
            let Some(Ok(_)) = session.run_until_cancelled(read).await else {
                return;
            };
            let token = u32::from_le_bytes(bytes);
            let mut registry = client.inner.transfers.registry();
            if session.is_cancelled() {
                return;
            }
            let incoming = registry.find_map_user(&username, |entry| {
                if entry.remote_token == Some(token) && !entry.session.is_cancelled() {
                    entry.incoming.take()
                } else {
                    None
                }
            });
            drop(registry);
            if let Some(incoming) = incoming {
                let _ = incoming.send(conn);
            }
        });
    }

    pub(crate) fn handle_peer_message(
        &self,
        client: &SoulseekClient,
        username: &str,
        remote: SocketAddr,
        msg: PeerIncoming,
        replies: &mut Replies,
    ) {
        let mut reply = |reply| {
            let queue = replies.get_or_insert_with(|| {
                let (queue, replies) = mpsc::channel(REPLY_QUEUE);
                self.send_replies(client, username, remote, replies);
                queue
            });
            let _ = queue.try_send(reply);
        };
        match msg {
            PeerIncoming::TransferResponse(response) => {
                let sender = self
                    .registry()
                    .active
                    .get_mut(&response.token)
                    .and_then(|entry| {
                        (entry.username == username && !entry.session.is_cancelled())
                            .then(|| entry.response.take())
                            .flatten()
                    });
                if let Some(sender) = sender {
                    let _ = sender.send(response);
                }
            }
            PeerIncoming::TransferRequest(request) if request.direction == Direction::Upload => {
                let mut registry = self.registry();
                let token = request.token;
                let known = registry
                    .user(username)
                    .find(|entry| {
                        entry.remote_token == Some(token) && !entry.session.is_cancelled()
                    })
                    .map(|entry| entry.filename == request.filename);
                if let Some(duplicate) = known {
                    drop(registry);
                    if !duplicate {
                        reply(Reply::RejectOffer(token));
                    }
                    return;
                }
                let entry = registry.find_user_mut(username, |entry| {
                    entry.direction == Direction::Download
                        && entry.filename == request.filename
                        && !entry.session.is_cancelled()
                });
                if let Some(entry) = entry {
                    if let Some(sender) = entry.offer.take()
                        && sender.send(request).is_ok()
                    {
                        // Deduplicate offers while the download is waiting for a local data slot.
                        entry.remote_token = Some(token);
                        return;
                    }
                    // Like upstream, only offers for downloads we no longer have are
                    // rejected; a re-offer for one still in progress is ignored.
                    tracing::debug!(%username, filename = %entry.filename, token, "Ignoring repeated offer for an active download");
                    return;
                }
                drop(registry);
                reply(Reply::RejectOffer(token));
            }
            PeerIncoming::TransferRequest(TransferRequest {
                filename, token, ..
            }) => {
                reply(Reply::Enqueue(filename, Some(token)));
            }
            PeerIncoming::QueueDownload(request) => reply(Reply::Enqueue(request.filename, None)),
            PeerIncoming::PlaceInQueueRequest(request) => reply(Reply::Place(request.filename)),
            PeerIncoming::PlaceInQueueResponse(response) => {
                client.inner.waiter.complete(
                    &place_key(username, &response.filename),
                    response.place_in_queue,
                );
            }
            PeerIncoming::UploadDenied(denial) => {
                self.fail_download(username, &denial.filename, rejected(&denial.message));
            }
            PeerIncoming::UploadFailed(failure) => {
                self.fail_download(
                    username,
                    &failure.filename,
                    Error::TransferReportedFailed(
                        "Download reported as failed by remote client".into(),
                    ),
                );
            }
            _ => {}
        }
    }

    fn fail_download(&self, username: &str, filename: &str, error: Error) {
        let sender = self.registry().find_map_user(username, |entry| {
            if entry.direction == Direction::Download
                && entry.filename == filename
                && !entry.session.is_cancelled()
            {
                entry.failure.take()
            } else {
                None
            }
        });
        if let Some(sender) = sender {
            let _ = sender.send(error);
        }
    }

    /// Sends one connection's replies in the order its requests arrived. A peer that asks
    /// for a folder, or for its places in the queue, sends one message per file: together,
    /// their answers would queue the files out of order and overflow the write queue.
    /// Ends after `replies` closes, or with the session.
    fn send_replies(
        &self,
        client: &SoulseekClient,
        username: &str,
        remote: SocketAddr,
        mut replies: mpsc::Receiver<Reply>,
    ) {
        let session = self.registry().session.clone();
        let client = client.clone();
        let username = username.to_owned();
        tokio::spawn(async move {
            let send = async {
                while let Some(reply) = replies.recv().await {
                    if let Err(error) = reply.send(&client, &username, remote, &session).await {
                        tracing::debug!(%username, %error, "Could not send peer transfer reply");
                    }
                }
            };
            let _ = session.run_until_cancelled(send).await;
        });
    }

    fn respond(&self, client: &SoulseekClient, username: &str, remote: SocketAddr, reply: Reply) {
        let session = self.registry().session.clone();
        let client = client.clone();
        let username = username.to_owned();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = session.cancelled() => {}
                result = reply.send(&client, &username, remote, &session) => {
                    if let Err(error) = result {
                        tracing::debug!(%username, %error, "Could not send peer transfer reply");
                    }
                }
            }
        });
    }

    async fn slot(
        &self,
        client: &SoulseekClient,
        direction: Direction,
    ) -> Option<SemaphorePermit<'_>> {
        let limit = {
            let options = client.inner.options.reading();
            match direction {
                Direction::Download => options.maximum_concurrent_downloads,
                Direction::Upload => options.maximum_concurrent_uploads,
            }
        };
        // ClientOptions uses usize::MAX for unlimited; it isn't a valid semaphore size.
        if limit > Semaphore::MAX_PERMITS {
            return None;
        }
        let slots = match direction {
            Direction::Download => &self.download_slots,
            Direction::Upload => &self.upload_slots,
        };
        Some(
            slots
                .get_or_init(|| Semaphore::new(limit))
                .acquire()
                .await
                .expect("transfer slots are never closed"),
        )
    }
}

/// The replies one connection's requests are owed, sent in order; started by the first.
/// The caller waits for room before each message, which needs at most one reply.
pub(crate) type Replies = Option<mpsc::Sender<Reply>>;

/// Replies waiting per connection before no more of its messages are read.
const REPLY_QUEUE: usize = 64;

pub(crate) enum Reply {
    RejectOffer(u32),
    Enqueue(String, Option<u32>),
    Place(String),
}

impl Reply {
    async fn send(
        self,
        client: &SoulseekClient,
        username: &str,
        remote: SocketAddr,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let peers = &client.inner.peers;
        let filename = match self {
            Self::RejectOffer(token) => {
                return peers
                    .send_to(
                        client,
                        username,
                        TransferResponse::rejected(token, "Cancelled").to_bytes(),
                        cancel,
                    )
                    .await;
            }
            Self::Enqueue(filename, legacy_token) => {
                let decision = client
                    .inner
                    .resolvers
                    .enqueue_download(username.into(), remote, filename.clone())
                    .await;
                if let Err(error) = decision {
                    let message = error.enqueue_rejection_message();
                    if let Some(token) = legacy_token {
                        peers
                            .send_to(
                                client,
                                username,
                                TransferResponse::rejected(token, &message).to_bytes(),
                                cancel,
                            )
                            .await?;
                    }
                    return peers
                        .send_to(
                            client,
                            username,
                            UploadDenied { filename, message }.to_bytes(),
                            cancel,
                        )
                        .await;
                }
                if let Some(token) = legacy_token {
                    peers
                        .send_to(
                            client,
                            username,
                            TransferResponse::rejected(token, "Queued").to_bytes(),
                            cancel,
                        )
                        .await?;
                }
                filename
            }
            Self::Place(filename) => filename,
        };
        if let Some(place_in_queue) = client
            .inner
            .resolvers
            .place_in_queue(username.into(), remote, filename.clone())
            .await
        {
            peers
                .send_to(
                    client,
                    username,
                    PlaceInQueueResponse {
                        filename,
                        place_in_queue,
                    }
                    .to_bytes(),
                    cancel,
                )
                .await?;
        }
        Ok(())
    }
}

struct ActiveTransfer {
    client: SoulseekClient,
    snapshot: Transfer,
    options: TransferOptions,
    session: CancellationToken,
    started: Option<Instant>,
}

impl ActiveTransfer {
    fn begin(
        client: &SoulseekClient,
        snapshot: Transfer,
        options: TransferOptions,
    ) -> Result<Self> {
        let mut registry = client.inner.transfers.registry();
        client.inner.ensure_logged_in(match snapshot.direction {
            Direction::Download => "download files",
            Direction::Upload => "upload files",
        })?;
        if registry.active.contains_key(&snapshot.token) {
            return Err(Error::DuplicateToken(format!(
                "Transfer token {} is already in use",
                snapshot.token
            )));
        }
        if registry.user(&snapshot.username).any(|entry| {
            entry.direction == snapshot.direction && entry.filename == snapshot.filename
        }) {
            return Err(Error::DuplicateTransfer(format!(
                "A {} of {} with user {} is already active",
                snapshot.direction, snapshot.filename, snapshot.username,
            )));
        }
        let session = registry.session.clone();
        registry.insert(
            snapshot.token,
            Pending {
                direction: snapshot.direction,
                username: snapshot.username.clone(),
                filename: snapshot.filename.clone(),
                session: session.clone(),
                response: None,
                offer: None,
                failure: None,
                remote_token: None,
                incoming: None,
            },
        );
        Ok(Self {
            client: client.clone(),
            snapshot,
            options,
            session,
            started: None,
        })
    }

    fn state(&mut self, state: State) {
        let previous = std::mem::replace(&mut self.snapshot.state, state);
        if state == State::IN_PROGRESS {
            self.started = Some(Instant::now());
            self.snapshot.start_time = Some(SystemTime::now());
        }
        if state.is_completed() {
            self.snapshot.end_time = Some(SystemTime::now());
        }
        if let Some(callback) = &self.options.state_changed {
            callback(previous, &self.snapshot);
        }
        self.client.inner.emit(Event::TransferStateChanged {
            previous,
            transfer: self.snapshot.clone(),
        });
    }

    fn progress(&mut self, bytes: u64) {
        let previous_bytes = std::mem::replace(&mut self.snapshot.bytes_transferred, bytes);
        let elapsed = self
            .started
            .map_or(0.0, |start| start.elapsed().as_secs_f64());
        if elapsed > 0.0 {
            self.snapshot.average_speed = (bytes - self.snapshot.start_offset) as f64 / elapsed;
        }
        if let Some(callback) = &self.options.progress_updated {
            callback(previous_bytes, &self.snapshot);
        }
    }

    fn finish(&mut self, result: &Result<()>) {
        let disposition = match result {
            Ok(()) => State::SUCCEEDED,
            Err(error) => {
                self.snapshot.exception = Some(error.to_string());
                match error {
                    Error::Cancelled => State::CANCELLED,
                    Error::Timeout(_) => State::TIMED_OUT,
                    Error::TransferRejected(_) => State::REJECTED,
                    Error::TransferSizeMismatch { .. } => State::ABORTED,
                    _ => State::ERRORED,
                }
            }
        };
        self.state(State::COMPLETED | disposition);
    }

    fn pending(&self, f: impl FnOnce(&mut Pending)) {
        if let Some(entry) = self
            .client
            .inner
            .transfers
            .registry()
            .active
            .get_mut(&self.snapshot.token)
        {
            f(entry);
        }
    }

    fn expect_incoming(&self) -> oneshot::Receiver<Connection> {
        let (tx, rx) = oneshot::channel();
        self.pending(|entry| {
            entry.incoming = Some(tx);
        });
        rx
    }

    async fn message_connection(&self, cancel: &CancellationToken) -> Result<MessageConnection> {
        self.client
            .inner
            .peers
            .get_message_connection(&self.client, &self.snapshot.username, cancel)
            .await
    }

    async fn outgoing_file(&self, token: u32, cancel: &CancellationToken) -> Result<Connection> {
        let mut conn = self
            .client
            .inner
            .peers
            .get_transfer_connection(&self.client, &self.snapshot.username, token, cancel)
            .await?;
        conn.write_all(&token.to_le_bytes()).await?;
        Ok(conn)
    }

    fn resolve_size(&mut self, expected: Option<u64>, reported: Option<u64>) -> Result<()> {
        let Some(remote_size) = reported else {
            return expected
                .map(|_| ())
                .ok_or_else(|| Error::Transfer("Peer did not report the download size".into()));
        };
        let local_size = expected.unwrap_or(self.snapshot.start_offset);
        let resolved = match expected {
            // A remote size of 0 for a file of 2 GiB or more is a 32-bit overflow.
            Some(size) if size != remote_size => {
                (remote_size == 0 && size >= i32::MAX as u64).then_some(size)
            }
            _ => Some(remote_size),
        };
        match resolved.filter(|&size| size >= self.snapshot.start_offset) {
            Some(size) => {
                self.snapshot.size = size;
                Ok(())
            }
            None => Err(Error::TransferSizeMismatch {
                message: format!(
                    "Transfer aborted: the remote size of {remote_size} is incompatible with expected size {local_size} and start offset {}",
                    self.snapshot.start_offset
                ),
                local_size,
                remote_size,
            }),
        }
    }

    async fn download(
        &mut self,
        output: OutputFactory,
        expected: Option<u64>,
        accepted: oneshot::Sender<()>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let client = self.client.clone();
        // Like upstream's global download semaphore, hold the slot from before the request
        // so the uploader is not left waiting for our TransferResponse once it offers.
        let _slot = client
            .inner
            .transfers
            .slot(&client, Direction::Download)
            .await;
        let peer = self.message_connection(cancel).await?;
        self.snapshot.ip_endpoint = Some(peer.remote());
        let (response, acknowledged) = oneshot::channel();
        let (offer_sender, offer) = oneshot::channel();
        self.pending(|entry| {
            entry.response = Some(response);
            entry.offer = Some(offer_sender);
        });
        let request = TransferRequest {
            direction: Direction::Download,
            token: self.snapshot.token,
            filename: self.snapshot.filename.clone(),
            file_size: 0,
        };
        self.state(State::REQUESTED);
        let response = self.request(&peer, request, acknowledged).await?;
        let ready = response.is_allowed;
        if ready {
            self.pending(|entry| {
                entry.offer = None;
            });
            self.resolve_size(expected, response.file_size)?;
        } else {
            let reason = response.message.as_deref().unwrap_or_default();
            if !reason
                .trim()
                .trim_end_matches('.')
                .eq_ignore_ascii_case("Queued")
            {
                return Err(rejected(reason));
            }
        }
        self.state(State::QUEUED | State::REMOTELY);
        let _ = accepted.send(());

        let offer = if ready {
            None
        } else {
            Some(receive(offer).await?)
        };
        if let Some(offer) = &offer {
            self.snapshot.remote_token = Some(offer.token);
            if let Err(error) = self.resolve_size(expected, Some(offer.file_size)) {
                client.inner.transfers.respond(
                    &client,
                    &self.snapshot.username,
                    peer.remote(),
                    Reply::RejectOffer(offer.token),
                );
                return Err(error);
            }
        }
        self.state(State::INITIALIZING);
        let conn = if let Some(offer) = offer {
            let peer = self.message_connection(cancel).await?;
            let incoming = self.expect_incoming();
            let limit = client
                .inner
                .options
                .reading()
                .transfer_connection_options
                .connect_timeout;
            let response =
                TransferResponse::allowed(offer.token, Some(self.snapshot.size)).to_bytes();
            timeout(MESSAGE_TIMEOUT, peer.send(response))
                .await
                .map_err(|_| sending_timed_out("the transfer answer", MESSAGE_TIMEOUT))??;
            match timeout(limit, receive(incoming)).await {
                Ok(result) => result?,
                Err(_) => {
                    self.pending(|entry| {
                        entry.incoming = None;
                    });
                    self.outgoing_file(offer.token, cancel).await?
                }
            }
        } else {
            self.outgoing_file(response.token, cancel).await?
        };
        self.snapshot.ip_endpoint = Some(conn.remote());
        stream::download(self, conn, output).await
    }

    async fn request(
        &self,
        peer: &MessageConnection,
        request: TransferRequest,
        acknowledged: oneshot::Receiver<TransferResponse>,
    ) -> Result<TransferResponse> {
        // Upstream bounds the acknowledgement by the peer connection inactivity timeout.
        let limit = {
            let options = self.client.inner.options.reading();
            options
                .peer_connection_options
                .inactivity_timeout
                .unwrap_or(MESSAGE_TIMEOUT)
        };
        timeout(limit, async {
            peer.send(request.to_bytes()).await?;
            tokio::select! {
                biased;
                response = receive(acknowledged) => response,
                _ = peer.closed() => Err(Error::Connection("Peer closed the transfer negotiation connection".into())),
            }
        })
        .await
        .map_err(|_| {
            Error::Timeout(format!(
                "The peer did not answer the transfer request within {} s",
                limit.as_secs()
            ))
        })?
    }

    async fn upload(
        &mut self,
        source: UploadInput,
        cancel: &CancellationToken,
        peer: &mut Option<MessageConnection>,
    ) -> Result<()> {
        if let Some(wait) = &self.options.slot_awaiter {
            wait(&self.snapshot).await?;
        }
        let client = self.client.clone();
        let _slot = client
            .inner
            .transfers
            .slot(&client, Direction::Upload)
            .await;
        let message = peer.insert(self.message_connection(cancel).await?);
        self.snapshot.ip_endpoint = Some(message.remote());
        let (response, acknowledged) = oneshot::channel();
        self.pending(|entry| {
            entry.response = Some(response);
        });
        let request = TransferRequest {
            direction: Direction::Upload,
            token: self.snapshot.token,
            filename: self.snapshot.filename.clone(),
            file_size: self.snapshot.size,
        };
        self.state(State::REQUESTED);
        let response = self.request(message, request, acknowledged).await?;
        if !response.is_allowed {
            return Err(rejected(response.message.as_deref().unwrap_or_default()));
        }
        self.state(State::INITIALIZING);
        let conn = self.outgoing_file(self.snapshot.token, cancel).await?;
        self.snapshot.ip_endpoint = Some(conn.remote());
        stream::upload(self, conn, source).await
    }

    fn report_upload_failure(&self, peer: Option<MessageConnection>, error: &Error) {
        let filename = self.snapshot.filename.clone();
        let frame = match error {
            Error::Cancelled => UploadDenied {
                filename,
                message: "Cancelled".into(),
            }
            .to_bytes(),
            _ => UploadFailed { filename }.to_bytes(),
        };
        let client = self.client.clone();
        let username = self.snapshot.username.clone();
        let session = self.session.clone();
        let limit = MESSAGE_TIMEOUT;
        tokio::spawn(async move {
            let send = async {
                if let Some(peer) = peer.filter(|peer| !peer.is_closed()) {
                    peer.send(frame).await
                } else {
                    client
                        .inner
                        .peers
                        .send_to(&client, &username, frame, &session)
                        .await
                }
            };
            tokio::select! {
                biased;
                _ = session.cancelled() => {}
                _ = timeout(limit, send) => {}
            }
        });
    }
}

impl Drop for ActiveTransfer {
    fn drop(&mut self) {
        let mut registry = self.client.inner.transfers.registry();
        registry.remove(self.snapshot.token);
    }
}

async fn receive<T>(receiver: oneshot::Receiver<T>) -> Result<T> {
    receiver
        .await
        .map_err(|_| Error::Connection("Transfer negotiation ended unexpectedly".into()))
}

/// A message to a peer that could not be sent in time: its connection stopped taking data.
fn sending_timed_out(what: &str, limit: Duration) -> Error {
    Error::Timeout(format!(
        "Could not send {what} to the peer within {} s",
        limit.as_secs()
    ))
}

fn rejected(reason: &str) -> Error {
    Error::TransferRejected(format!("Transfer rejected: {reason}"))
}

fn place_key(username: &str, filename: &str) -> WaitKey {
    WaitKey(
        "transfer_place_in_queue",
        format!("{}:{username}{filename}", username.len()),
    )
}

impl SoulseekClient {
    /// Asks `username` for our place in their upload queue for `filename`
    /// (PlaceInQueueRequest → PlaceInQueueResponse). The download must be active
    /// locally → otherwise [`Error::TransferNotFound`]
    /// (`"A download of {filename} from user {username} is not active"`).
    pub async fn get_download_place_in_queue(
        &self,
        username: &str,
        filename: &str,
        cancel: CancellationToken,
    ) -> Result<u32> {
        require_non_blank(username, "username")?;
        require_non_blank(filename, "filename")?;
        self.inner.ensure_logged_in("get download place in queue")?;
        let session = {
            let registry = self.inner.transfers.registry();
            registry
                .user(username)
                .find(|entry| {
                    entry.direction == Direction::Download
                        && entry.filename == filename
                        && !entry.session.is_cancelled()
                })
                .map(|entry| entry.session.clone())
        }
        .ok_or_else(|| {
            Error::TransferNotFound(format!(
                "A download of {filename} from user {username} is not active"
            ))
        })?;
        let limit = MESSAGE_TIMEOUT;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            _ = session.cancelled() => Err(Error::Disconnected),
            result = async {
                let peer = self.inner.peers.get_message_connection(self, username, &cancel).await?;
                let response = self.inner.waiter.wait::<u32>(place_key(username, filename), Some(limit));
                timeout(limit, peer.send(PlaceInQueueRequest { filename: filename.into() }.to_bytes()))
                    .await
                    .map_err(|_| sending_timed_out("the queue position request", limit))??;
                response.await
            } => result,
        }
    }

    /// Enqueues a download of `filename` from `username`; resolves once the peer
    /// has accepted the request (transfer started) or queued it remotely, and the
    /// returned handle resolves when the transfer ends.
    ///
    /// * `size`: expected size; `None` accepts the size reported by the peer.
    ///   A differing remote size aborts with [`Error::TransferSizeMismatch`], unless the
    ///   peer reports 0 for a file of 2 GiB or more (a 32-bit overflow).
    /// * `start_offset`: resume offset (must be ≤ size). The output stream is seeked when
    ///   [`TransferOptions::seek_output_stream_automatically`].
    /// * `token`: unique local token, generated when `None`
    ///   ([`Error::DuplicateToken`]); an active download of the same file from the
    ///   same user → [`Error::DuplicateTransfer`].
    /// * At most [`crate::ClientOptions::maximum_concurrent_downloads`] transfer data at
    ///   once; throughput is limited by [`crate::ClientOptions::maximum_download_speed`]
    ///   and [`TransferOptions::governor`].
    ///
    /// States (raised as [`Event::TransferStateChanged`] and via
    /// `options.state_changed`): `QUEUED | LOCALLY` → `REQUESTED` →
    /// `QUEUED | REMOTELY` → `INITIALIZING` → `IN_PROGRESS` → `COMPLETED |` one of
    /// `SUCCEEDED`, `CANCELLED`, `TIMED_OUT`, `ERRORED`, `REJECTED`, `ABORTED`.
    /// Errors: [`Error::UserOffline`], [`Error::TransferRejected`]
    /// (`"Transfer rejected: {reason}"`), [`Error::TransferReportedFailed`]
    /// (UploadFailed), [`Error::Timeout`], [`Error::Cancelled`].
    #[expect(clippy::too_many_arguments)]
    pub async fn enqueue_download(
        &self,
        username: &str,
        filename: &str,
        output: OutputFactory,
        size: Option<u64>,
        start_offset: u64,
        token: Option<u32>,
        options: TransferOptions,
        cancel: CancellationToken,
    ) -> Result<TransferHandle> {
        require_non_blank(username, "username")?;
        require_non_blank(filename, "remote filename")?;
        if size.is_some_and(|size| start_offset > size) {
            return Err(Error::Argument(
                "The start offset must be less than or equal to the size".into(),
            ));
        }
        self.inner.ensure_logged_in("download files")?;
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let token = token.unwrap_or_else(|| self.get_next_token());
        let snapshot = Transfer::new(
            Direction::Download,
            username,
            filename,
            token,
            State::NONE,
            size.unwrap_or_default(),
            start_offset,
        );
        let mut transfer = ActiveTransfer::begin(self, snapshot, options)?;
        let (accepted, ready) = oneshot::channel();
        let (complete, completion) = oneshot::channel();
        let (failure, failed) = oneshot::channel();
        transfer.pending(|entry| {
            entry.failure = Some(failure);
        });
        tokio::spawn(async move {
            transfer.state(State::QUEUED | State::LOCALLY);
            let session = transfer.session.clone();
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(Error::Cancelled),
                _ = session.cancelled() => Err(Error::Disconnected),
                error = receive(failed) => Err(error.unwrap_or_else(|error| error)),
                result = transfer.download(output, size, accepted, &cancel) => result,
            };
            transfer.finish(&result);
            let result = result.map(|()| transfer.snapshot.clone());
            drop(transfer);
            let _ = complete.send(result);
        });
        let handle = TransferHandle::new(token, completion);
        if ready.await.is_err() {
            return Err(handle.wait().await.err().unwrap_or_else(|| {
                Error::Transfer("Download ended before it was accepted".into())
            }));
        }
        Ok(handle)
    }

    /// Enqueues an upload of `filename` (the name requested by the peer) to
    /// `username`; resolves once registered locally and the handle resolves when
    /// the transfer ends.
    ///
    /// `token`/duplicates as for downloads ([`Error::DuplicateToken`],
    /// [`Error::DuplicateTransfer`]). The upload waits in `QUEUED | LOCALLY` for
    /// [`TransferOptions::slot_awaiter`] and a global slot
    /// ([`crate::ClientOptions::maximum_concurrent_uploads`]), then sends TransferRequest
    /// (`REQUESTED`); the peer's rejection → [`Error::TransferRejected`]. Data is
    /// sent from the offset requested by the peer, rate-limited by
    /// [`crate::ClientOptions::maximum_upload_speed`] and the governor. After the last
    /// byte the client waits up to 3 s for the peer to close the connection. States
    /// and events as for downloads.
    pub async fn enqueue_upload(
        &self,
        username: &str,
        filename: &str,
        input: UploadInput,
        token: Option<u32>,
        options: TransferOptions,
        cancel: CancellationToken,
    ) -> Result<TransferHandle> {
        require_non_blank(username, "username")?;
        require_non_blank(filename, "remote filename")?;
        self.inner.ensure_logged_in("upload files")?;
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if self.inner.transfers.registry().session.is_cancelled() {
            return Err(Error::Disconnected);
        }
        let size = input.size;
        let token = token.unwrap_or_else(|| self.get_next_token());
        let snapshot = Transfer::new(
            Direction::Upload,
            username,
            filename,
            token,
            State::NONE,
            size,
            0,
        );
        let mut transfer = ActiveTransfer::begin(self, snapshot, options)?;
        let (complete, completion) = oneshot::channel();
        tokio::spawn(async move {
            transfer.state(State::QUEUED | State::LOCALLY);
            let session = transfer.session.clone();
            let mut peer = None;
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(Error::Cancelled),
                _ = session.cancelled() => Err(Error::Disconnected),
                result = transfer.upload(input, &cancel, &mut peer) => result,
            };
            transfer.finish(&result);
            if let Err(error) = &result
                && !session.is_cancelled()
            {
                transfer.report_upload_failure(peer, error);
            }
            let result = result.map(|()| transfer.snapshot.clone());
            drop(transfer);
            let _ = complete.send(result);
        });
        Ok(TransferHandle::new(token, completion))
    }
}
