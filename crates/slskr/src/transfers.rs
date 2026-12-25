//! Persistent Soulseek transfers, upload scheduling, and live progress.

mod api;
mod backoff;
mod bans;
mod destination;
mod folder;
mod inserts;
mod queue;
mod store;

pub use api::routes;
pub(crate) use destination::mode as parse_file_mode;

use crate::sync::Locked as _;
use std::{
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use jiff::Timestamp;
use slskr_types::{
    config::{Config, DownloadsConfig, OnConflict},
    events::{DirectoryComplete, EventData, FileComplete},
    realtime::{Event as LiveEvent, Topic},
    telemetry::{CompletedMetrics, CurrentMetrics, UploadSlots},
    transfers::{
        Batch, DownloadFile, EnqueueFailure, EnqueuedDownloads, Transfer, TransferDirection,
        TransferState, TransferStateCount,
    },
};
use soulseek::{
    Error, TransferOptions,
    client::{OutputFactory, TransferInput, TransferOutput, UploadInput},
};
use tokio::sync::{Semaphore, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    app::{AppState, Core},
    db::Database,
    events::EventService,
    shares::ShareService,
    users::UserService,
};
use queue::{Bandwidth, UploadHistory, UploadQueue};

#[cfg(test)]
pub(crate) use store::MIGRATIONS as TRANSFER_MIGRATIONS;
pub(crate) use store::{
    date as stored_date, direction_name, id as stored_id, mask_addresses, parse_direction,
    state_from_bits, timestamp as stored_time,
};

#[derive(Clone)]
pub struct TransferService(Arc<Inner>);

struct Inner {
    core: Core,
    events: EventService,
    users: UserService,
    shares: ShareService,
    db: Database,
    /// Searches of the lists: one can read every row, which must not hold up writes.
    search_db: Database,
    list_epoch: Uuid,
    /// Per direction, bumped after every write to that direction's stored transfers (see
    /// [`TransferService::wrote`]), so a write to one list does not invalidate the other's ETag.
    list_revisions: [AtomicU64; 2],
    runtime: Mutex<Runtime>,
    writes: tokio::sync::Mutex<()>,
    upload_inserts: Mutex<inserts::UploadInserts>,
    ready: watch::Sender<Option<Result<(), String>>>,
    /// Cancelled once the service's task has ended, after its last writes at shutdown.
    stopped: CancellationToken,
    download_requests: Semaphore,
}

#[derive(Default)]
struct Runtime {
    active: HashMap<String, Active>,
    // Active entries per (user, filename). A count, because a finished entry
    // can linger while a re-request for the same file is already active.
    files: [HashMap<String, HashMap<String, usize>>; 2],
    uploads: UploadQueue,
    history: UploadHistory,
    bandwidth: Bandwidth,
    backoff: backoff::UploadBackoff,
    /// The user holds that queued uploads show now (see [`Self::show_user_holds`]).
    shown_holds: HashMap<String, Timestamp>,
    completed: [CompletedMetrics; 2],
}

struct Active {
    transfer: Transfer,
    cancel: CancellationToken,
    done: CancellationToken,
    endpoint: Option<SocketAddr>,
    stored: bool,
    user_cancelled: bool,
    /// File-specific delay, independent of a hold on all uploads to the peer.
    file_hold: Option<Timestamp>,
    /// Cancelled because the peer refused other files as no longer wanted.
    dropped: bool,
    /// A change other than byte progress waits to be persisted (on the next flush).
    dirty: bool,
    /// Byte progress waits to be persisted (every [`PROGRESS_PERSIST_INTERVAL`]).
    progress: bool,
    /// When this entry was last persisted.
    persisted_at: Instant,
    /// A change waits to be published to the `transfers` topic (on the next flush).
    changed: bool,
    offset: u64,
    remote_size_invalid: bool,
}

impl Active {
    /// Cancelled requests can linger while the wire task tells the peer.
    fn cancelled_while_queued(&self) -> bool {
        self.transfer.direction == TransferDirection::Upload
            && is_queued(self.transfer.state)
            && self.cancel.is_cancelled()
    }

    fn show_hold(&mut self, user_hold: Option<Timestamp>) {
        let until = self.file_hold.max(user_hold);
        if self.transfer.next_attempt_at != until {
            self.transfer.next_attempt_at = until;
            self.touch();
        }
    }

    /// Records a change that is persisted and published on the next flush.
    fn touch(&mut self) {
        self.dirty = true;
        self.changed = true;
    }

    /// The transfer as listed `now`, with fresh derived fields.
    fn current(&self, now: Timestamp) -> Transfer {
        let mut transfer = self.transfer.clone();
        transfer.refresh_derived(now);
        transfer
    }
}

/// Byte progress of a transfer is persisted at most this often; the in-memory entry
/// serves live values meanwhile. Other changes are persisted on the next flush.
const PROGRESS_PERSIST_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default)]
struct DownloadContext {
    batch: Option<Batch>,
    search_text: Option<String>,
}

impl Runtime {
    fn uploads_for_limits(&self, username: &str) -> impl Iterator<Item = &Transfer> {
        self.active.values().filter_map(move |entry| {
            let t = &entry.transfer;
            // Include running uploads until they actually finish.
            (t.direction == TransferDirection::Upload
                && t.username == username
                && t.ended_at.is_none()
                && !entry.cancelled_while_queued())
            .then_some(t)
        })
    }

    /// Starts queued uploads in free slots, skipping users the backoff holds.
    fn dispatch_uploads(&mut self, users: &UserService, cfg: &Config, slots: u32) {
        let Runtime {
            uploads, backoff, ..
        } = self;
        uploads.dispatch(users, cfg, slots, |user| backoff.user_delay(user));
        self.show_user_holds();
    }

    /// Cancels the queued uploads of `username`, who refused several files as no longer
    /// wanted (see [`backoff`]). Files already being sent are left to finish.
    fn drop_queued_uploads(&mut self, username: &str) {
        let mut dropped = 0;
        for entry in self.active.values_mut() {
            let t = &entry.transfer;
            if t.direction == TransferDirection::Upload
                && t.username == username
                && t.state.is_queued()
                && !entry.cancel.is_cancelled()
            {
                entry.dropped = true;
                entry.cancel.cancel();
                dropped += 1;
            }
        }
        if dropped > 0 {
            self.uploads.prune_cancelled();
            tracing::info!(
                %username,
                dropped,
                "cancelled queued uploads: the user refused several as no longer wanted"
            );
        }
    }

    /// Sets `next_attempt_at` on the queued uploads of held users to when the hold ends,
    /// and clears it once it has. A file's own hold (see
    /// [`TransferService::hold_failing_upload`]) is left alone unless the user's is later.
    fn show_user_holds(&mut self) {
        let Runtime {
            active,
            backoff,
            uploads,
            shown_holds,
            ..
        } = self;
        // Files show the hold as they join the queue, so only a hold that began, moved or
        // ended needs a walk through it.
        let holds = uploads
            .users()
            .filter_map(|user| Some((user.to_owned(), backoff.user_held_until(user)?)))
            .collect::<HashMap<_, _>>();
        if holds == *shown_holds {
            return;
        }
        for entry in active.values_mut() {
            let t = &entry.transfer;
            if t.direction == TransferDirection::Upload && t.state.is_queued() {
                entry.show_hold(holds.get(&t.username).copied());
            }
        }
        *shown_holds = holds;
    }

    fn has(&self, direction: TransferDirection, username: &str, filename: &str) -> bool {
        self.files[direction_index(direction)]
            .get(username)
            .is_some_and(|files| files.contains_key(filename))
    }

    /// Like [`Self::has`], but ignores entries that already ended and are only
    /// waiting for the progress loop to flush and drop them.
    fn has_unfinished(&self, direction: TransferDirection, username: &str, filename: &str) -> bool {
        self.has(direction, username, filename)
            && self.active.values().any(|entry| {
                let t = &entry.transfer;
                t.direction == direction
                    && t.ended_at.is_none()
                    && t.username == username
                    && t.filename == filename
            })
    }

    fn insert(
        &mut self,
        mut transfer: Transfer,
        cancel: CancellationToken,
        endpoint: Option<SocketAddr>,
        stored: bool,
    ) {
        self.files[direction_index(transfer.direction)]
            .entry(transfer.username.clone())
            .or_default()
            .entry(transfer.filename.clone())
            .and_modify(|count| *count += 1)
            .or_insert(1);
        if transfer.direction == TransferDirection::Upload {
            transfer.next_attempt_at = self.backoff.user_held_until(&transfer.username);
        }
        self.active.insert(
            transfer.id.clone(),
            Active {
                remote_size_invalid: false,
                transfer,
                cancel,
                endpoint,
                stored,
                done: CancellationToken::new(),
                user_cancelled: false,
                file_hold: None,
                dropped: false,
                dirty: false,
                progress: false,
                persisted_at: Instant::now(),
                // Published once stored.
                changed: true,
                offset: 0,
            },
        );
    }

    /// Puts an upload back in the queue when the server session ended under it, as a
    /// restart does (see [`store::initialize`]).
    fn requeue_upload(
        &mut self,
        t: &Transfer,
        cancel: &CancellationToken,
    ) -> oneshot::Receiver<()> {
        let user_hold = self.backoff.user_held_until(&t.username);
        if let Some(entry) = self.active.get_mut(&t.id) {
            entry.transfer.state = TransferState::QueuedLocally;
            entry.transfer.started_at = None;
            entry.transfer.average_speed = 0.0;
            entry.touch();
            entry.show_hold(user_hold);
        }
        self.uploads.requeue(t, cancel.clone())
    }

    fn remove(&mut self, id: &str) {
        let Some(Active {
            transfer: t, done, ..
        }) = self.active.remove(id)
        else {
            return;
        };
        let users = &mut self.files[direction_index(t.direction)];
        if let Some(files) = users.get_mut(&t.username) {
            if let Some(count) = files.get_mut(&t.filename) {
                *count -= 1;
                if *count == 0 {
                    files.remove(&t.filename);
                }
            }
            if files.is_empty() {
                users.remove(&t.username);
            }
        }
        if t.direction == TransferDirection::Upload && !t.state.is_complete() {
            self.uploads.release(id);
        }
        done.cancel();
    }
}

impl TransferService {
    pub fn new(
        core: &Core,
        events: &EventService,
        users: &UserService,
        shares: &ShareService,
    ) -> anyhow::Result<Self> {
        let path = core.paths.db_dir.join("transfers.db");
        let db = Database::open(&path, store::MIGRATIONS)?;
        Ok(Self(Arc::new(Inner {
            core: core.clone(),
            events: events.clone(),
            users: users.clone(),
            shares: shares.clone(),
            search_db: db.reader()?,
            db,
            list_epoch: Uuid::new_v4(),
            list_revisions: Default::default(),
            runtime: Mutex::default(),
            writes: tokio::sync::Mutex::new(()),
            upload_inserts: Mutex::default(),
            ready: watch::channel(None).0,
            stopped: CancellationToken::new(),
            download_requests: Semaphore::new(2),
        })))
    }

    /// Waits until the service has ended after a shutdown, with its progress and upload
    /// backoff saved.
    pub async fn stopped(&self) {
        self.0.stopped.cancelled().await;
    }

    pub fn start(&self, app: AppState) {
        let service = self.clone();
        tokio::spawn(async move {
            let _stopped = service.0.stopped.clone().drop_guard();
            match store::initialize(service.database()).await {
                Ok(recovered) => {
                    // Before the queue starts: held users and files stay held.
                    match store::load_backoff(service.database()).await {
                        Ok(saved) => service.runtime().backoff.restore(saved),
                        Err(error) => tracing::warn!(%error, "could not load the upload backoff"),
                    }
                    service.recover(&app, recovered).await;
                    service.0.ready.send_replace(Some(Ok(())));
                    let pruner = service.clone();
                    tokio::spawn(async move { pruner.prune_banned().await });
                }
                Err(error) => {
                    tracing::error!(%error, "could not initialize transfers");
                    service.0.ready.send_replace(Some(Err(error.to_string())));
                    return;
                }
            }

            let mut options = service.0.core.options.subscribe();
            let mut blacklist = options.borrow().blacklist.clone();
            let mut progress = tokio::time::interval(Duration::from_millis(250));
            let mut retention = tokio::time::interval(Duration::from_mins(1));
            progress.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            retention.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = service.0.core.shutdown.cancelled() => {
                        service.flush_with(true).await;
                        let saved = service.runtime().backoff.save();
                        if let Err(error) = store::save_backoff(service.database(), saved).await {
                            tracing::warn!(%error, "could not save the upload backoff");
                        }
                        break;
                    }
                    _ = progress.tick() => {
                        service.flush().await;
                        service.wake_held_uploads();
                    }
                    _ = retention.tick() => {
                        {
                            let mut runtime = service.runtime();
                            runtime.history.prune();
                            runtime.backoff.prune();
                        }
                        let cfg = service.0.core.options.get();
                        let pruned = store::prune(service.database(), &cfg.retention).await;
                        let purged = store::purge(service.database()).await;
                        if let Err(error) = &purged {
                            tracing::warn!(%error, "could not delete old removed transfers");
                        }
                        // Most ticks remove nothing; keep idle lists cacheable then.
                        if pruned.as_ref().map_or(true, |removed| !removed.is_empty())
                            || purged.as_ref().map_or(true, |deleted| *deleted > 0)
                        {
                            service.wrote(TransferDirection::Download);
                            service.wrote(TransferDirection::Upload);
                        }
                        match pruned {
                            Ok(removed) => service.publish_removed(removed),
                            Err(error) => tracing::warn!(%error, "could not apply transfer retention"),
                        }
                    }
                    change = options.changed() => {
                        if change.is_err() { break; }
                        let cfg = options.borrow_and_update().clone();
                        let mut runtime = service.runtime();
                        runtime.bandwidth.reload(&cfg);
                        let mut cancelled = false;
                        for entry in runtime.active.values() {
                            if entry.transfer.direction == TransferDirection::Upload && is_queued(entry.transfer.state)
                                && service.0.users.is_blacklisted(&entry.transfer.username, entry.endpoint.map(|e| e.ip()))
                            {
                                entry.cancel.cancel();
                                cancelled = true;
                            }
                        }
                        if cancelled {
                            runtime.uploads.prune_cancelled();
                        }
                        runtime.dispatch_uploads(&service.0.users, &cfg, service.upload_slots(&cfg));
                        drop(runtime);
                        if cfg.blacklist != blacklist {
                            blacklist = cfg.blacklist.clone();
                            let pruner = service.clone();
                            tokio::spawn(async move { pruner.prune_banned().await });
                        }
                    }
                }
            }
        });
    }

    fn runtime(&self) -> MutexGuard<'_, Runtime> {
        self.0.runtime.locked()
    }

    pub fn database(&self) -> &Database {
        &self.0.db
    }

    /// The connection to read a list or its summary with `filter`.
    fn list_database(&self, filter: &store::ListFilter) -> &Database {
        if filter.query.is_some() {
            &self.0.search_db
        } else {
            &self.0.db
        }
    }

    async fn ready(&self) -> anyhow::Result<()> {
        let mut ready = self.0.ready.subscribe();
        let initialized = ready.wait_for(Option::is_some).await?;
        initialized
            .as_ref()
            .expect("initialized transfer service")
            .clone()
            .map_err(anyhow::Error::msg)
    }

    fn request_permit(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        self.0.download_requests.try_acquire().ok()
    }

    fn upload_slots(&self, cfg: &Config) -> u32 {
        // The SDK owns a fixed data semaphore. A reload can lower the daemon
        // queue limit immediately, but increases beyond that semaphore need a restart.
        cfg.uploads
            .slots
            .min(self.0.core.options.startup().uploads.slots)
    }

    pub fn enqueue_upload(
        &self,
        username: &str,
        endpoint: SocketAddr,
        filename: &str,
    ) -> Result<(), String> {
        if self.0.core.shutdown.is_cancelled() || !matches!(*self.0.ready.borrow(), Some(Ok(()))) {
            return Err("Transfer service unavailable".into());
        }
        // Shared names are backslash-masked and resolved exactly, as upstream
        // does; a '/' spelling must not alias (and re-queue) the same file.
        if filename.contains('/') || self.0.users.is_blacklisted(username, Some(endpoint.ip())) {
            return Err("File not shared.".into());
        }
        if self
            .runtime()
            .has_unfinished(TransferDirection::Upload, username, filename)
        {
            return Ok(());
        }
        let (source, size) = self
            .0
            .shares
            .resolve_file(filename)
            .map_err(|_| "File not shared.")?;
        if size > i64::MAX as u64 {
            return Err("File too large.".into());
        }
        let cancel = self.0.core.shutdown.child_token();
        let transfer = new_transfer(
            TransferDirection::Upload,
            username,
            filename.into(),
            size,
            None,
        );
        let cfg = self.0.core.options.get();
        let receiver = {
            let mut runtime = self.runtime();
            if runtime.has_unfinished(TransferDirection::Upload, username, filename) {
                return Ok(());
            }
            let group = self.0.users.group(username);
            runtime.history.check(
                runtime.uploads_for_limits(username),
                &cfg,
                &group,
                username,
                size,
            )?;
            let receiver = runtime.uploads.push(&transfer, cancel.clone());
            runtime.insert(transfer.clone(), cancel.clone(), Some(endpoint), false);
            receiver
        };
        let service = self.clone();
        tokio::spawn(async move {
            service.run_upload(transfer, source, cancel, receiver).await;
        });
        Ok(())
    }

    pub fn place_in_queue(&self, username: &str, filename: &str) -> Option<u32> {
        let cfg = self.0.core.options.get();
        let runtime = self.runtime();
        runtime
            .uploads
            .position(&self.0.users, &cfg, username, filename, |user| {
                runtime.backoff.user_delay(user).is_some()
            })
    }

    pub fn upload_info_for(&self, username: &str) -> (u32, u32, bool) {
        let cfg = self.0.core.options.get();
        let runtime = self.runtime();
        runtime.uploads.forecast(
            &self.0.users,
            &cfg,
            self.upload_slots(&cfg),
            username,
            |user| runtime.backoff.user_delay(user).is_some(),
        )
    }

    pub fn metrics(&self) -> CurrentMetrics {
        let limit = self.upload_slots(&self.0.core.options.get());
        let runtime = self.runtime();
        let mut metrics = CurrentMetrics {
            upload_slots: UploadSlots {
                used: runtime.uploads.slots_used(),
                limit,
            },
            ..Default::default()
        };
        let mut in_progress = [HashSet::new(), HashSet::new()];
        let mut queued = [HashSet::new(), HashSet::new()];
        for entry in runtime.active.values() {
            let t = &entry.transfer;
            let (index, direction) = match t.direction {
                TransferDirection::Download => (0, &mut metrics.downloads),
                TransferDirection::Upload => (1, &mut metrics.uploads),
            };
            if is_queued(t.state) {
                if entry.cancelled_while_queued() {
                    continue;
                }
                queued[index].insert(t.username.as_str());
                direction.queued.files += 1;
                direction.queued.bytes += t.size;
            } else if is_running(t.state) {
                in_progress[index].insert(t.username.as_str());
                direction.in_progress.files += 1;
                direction.in_progress.total_speed += t.average_speed;
            }
        }
        for (index, direction) in [(0, &mut metrics.downloads), (1, &mut metrics.uploads)] {
            direction.queued.users = queued[index].len() as u64;
            direction.in_progress.users = in_progress[index].len() as u64;
            if direction.in_progress.files > 0 {
                direction.in_progress.average_speed =
                    direction.in_progress.total_speed / direction.in_progress.files as f64;
            }
            direction.completed = runtime.completed[index].clone();
        }
        metrics
    }

    /// The total download and upload speeds, as in [`Self::metrics`].
    pub fn speeds(&self) -> [f64; 2] {
        let mut speeds = [0.0; 2];
        for entry in self.runtime().active.values() {
            let t = &entry.transfer;
            if is_running(t.state) {
                speeds[usize::from(t.direction == TransferDirection::Upload)] += t.average_speed;
            }
        }
        speeds
    }

    async fn recover(&self, app: &AppState, recovered: store::Recovered) {
        let store::Recovered {
            history,
            downloads,
            uploads,
        } = recovered;
        let mut contexts = HashMap::<String, Arc<DownloadContext>>::new();
        let mut jobs = Vec::with_capacity(downloads.len());
        let throttle = Arc::new(Semaphore::new(5));
        for transfer in downloads {
            let context = match &transfer.batch_id {
                Some(id) => {
                    if let Some(context) = contexts.get(id) {
                        context.clone()
                    } else {
                        let batch = match store::batch_info(self.database(), id.clone()).await {
                            Ok(batch) => batch,
                            Err(error) => {
                                tracing::warn!(%error, %id, "could not recover transfer batch");
                                continue;
                            }
                        };
                        let context = Arc::new(DownloadContext::new(app, batch));
                        contexts.insert(id.clone(), context.clone());
                        context
                    }
                }
                None => Arc::default(),
            };
            let cancel = self.0.core.shutdown.child_token();
            jobs.push((transfer, context, cancel));
        }
        let mut upload_jobs = Vec::with_capacity(uploads.len());
        {
            let mut runtime = self.runtime();
            for started in history {
                runtime.history.record_start(started);
            }
            for (transfer, _, cancel) in &jobs {
                runtime.insert(transfer.clone(), cancel.clone(), None, true);
            }
            // Pushed in the stored order, so uploads keep their places in the queue.
            for transfer in uploads {
                let cancel = self.0.core.shutdown.child_token();
                let slot = runtime.uploads.push(&transfer, cancel.clone());
                runtime.insert(transfer.clone(), cancel.clone(), None, true);
                upload_jobs.push((transfer, cancel, slot));
            }
            // Schedule the wake-up for restored user holds even before login.
            let cfg = self.0.core.options.get();
            runtime.dispatch_uploads(&self.0.users, &cfg, self.upload_slots(&cfg));
        }
        if !upload_jobs.is_empty() {
            tracing::info!(
                count = upload_jobs.len(),
                "requeued uploads interrupted by a restart"
            );
        }
        for (transfer, context, cancel) in jobs {
            let service = self.clone();
            let throttle = throttle.clone();
            tokio::spawn(async move {
                service
                    .run_download(transfer, context, throttle, cancel)
                    .await;
            });
        }
        for (transfer, cancel, slot) in upload_jobs {
            let service = self.clone();
            tokio::spawn(async move { service.resume_upload(transfer, cancel, slot).await });
        }
    }

    /// Runs an upload recovered from the store, once the shares are indexed so that the
    /// file can be resolved.
    async fn resume_upload(
        &self,
        t: Transfer,
        cancel: CancellationToken,
        slot: oneshot::Receiver<()>,
    ) {
        let result = async {
            // Restored file delays run even while we wait for a new session.
            self.hold_failing_upload(&t, &cancel).await;
            self.wait_for_login(&cancel).await?;
            let source = self.shared_source(&t, &cancel).await?;
            self.upload(&t, source, &cancel, slot).await
        }
        .await;
        self.finish(&t.id, result).await;
    }

    /// The local path of a recovered upload, once the shares are indexed. Fails if the
    /// peer is now blacklisted, or the file is no longer shared or has changed size.
    async fn shared_source(
        &self,
        t: &Transfer,
        cancel: &CancellationToken,
    ) -> soulseek::Result<PathBuf> {
        let mut states = self.0.core.state.subscribe();
        while !self.0.shares.is_indexed() {
            tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                changed = states.changed() => if changed.is_err() { return Err(Error::Cancelled) },
            }
        }
        if self.0.users.is_blacklisted(&t.username, None) {
            return Err(stream_error("File not shared."));
        }
        let shares = self.0.shares.clone();
        let filename = t.filename.clone();
        let (path, size) = tokio::task::spawn_blocking(move || shares.resolve_file(&filename))
            .await
            .map_err(task_error)?
            .map_err(|_| stream_error("File not shared."))?;
        if size != t.size {
            return Err(stream_error("Shared file changed before upload began"));
        }
        Ok(path)
    }

    async fn enqueue_downloads(
        &self,
        username: String,
        files: Vec<DownloadFile>,
        root: Option<String>,
        context: DownloadContext,
    ) -> anyhow::Result<EnqueuedDownloads> {
        self.ready().await?;
        let service = self.clone();
        tokio::spawn(async move {
            let context = Arc::new(context);
            let cancel = service.0.core.shutdown.child_token();
            let mut response = EnqueuedDownloads {
                files: files.len(),
                ..EnqueuedDownloads::default()
            };
            // Saves and drops downloads already reported as ended, so that they can be
            // enqueued again.
            service.flush().await;
            {
                let mut runtime = service.runtime();
                for file in files {
                    if runtime.has(TransferDirection::Download, &username, &file.filename) {
                        response.failed.push(EnqueueFailure {
                            filename: file.filename,
                            error: "Skipped: Already in progress".into(),
                        });
                        continue;
                    }
                    let mut transfer = new_transfer(
                        TransferDirection::Download,
                        &username,
                        file.filename,
                        file.size,
                        context.batch.as_ref().map(|b| b.id.clone()),
                    );
                    transfer.root.clone_from(&root);
                    runtime.insert(transfer.clone(), cancel.child_token(), None, false);
                    response.enqueued.push(transfer);
                }
            }
            if response.enqueued.is_empty() {
                return Ok(response);
            }
            let inserted = store::insert(service.database(), response.enqueued.clone()).await;
            service.wrote(TransferDirection::Download);
            match inserted {
                Ok(superseded) => service.publish_removed(superseded),
                Err(error) => {
                    let mut runtime = service.runtime();
                    for transfer in &response.enqueued {
                        runtime.remove(&transfer.id);
                    }
                    return Err(error);
                }
            }
            let count = response.enqueued.len();
            let throttle = Arc::new(Semaphore::new(if count > 30 { 5 } else { count }));
            for transfer in &response.enqueued {
                let service = service.clone();
                let context = context.clone();
                let throttle = throttle.clone();
                let transfer = transfer.clone();
                let cancel = {
                    let mut runtime = service.runtime();
                    // Nothing removes an unstored entry today; skip rather than panic if
                    // that changes, since the rows are already stored.
                    let Some(entry) = runtime.active.get_mut(&transfer.id) else {
                        continue;
                    };
                    entry.stored = true;
                    entry.cancel.clone()
                };
                tokio::spawn(async move {
                    service
                        .run_download(transfer, context, throttle, cancel)
                        .await;
                });
            }
            Ok(response)
        })
        .await?
    }

    async fn run_upload(
        &self,
        transfer: Transfer,
        source: PathBuf,
        cancel: CancellationToken,
        slot: oneshot::Receiver<()>,
    ) {
        let id = &transfer.id;
        if let Err(error) = self.store_upload(transfer.clone()).await {
            tracing::warn!(%error, %id, "could not persist queued upload");
            self.runtime().remove(id);
            return;
        }
        if let Some(entry) = self.runtime().active.get_mut(id) {
            entry.stored = true;
        }
        self.hold_failing_upload(&transfer, &cancel).await;
        let result = self.upload(&transfer, source, &cancel, slot).await;
        self.finish(id, result).await;
    }

    /// Runs the upload queue again once a held user's delay has passed.
    fn wake_held_uploads(&self) {
        let mut runtime = self.runtime();
        if runtime.uploads.wake_due() {
            let cfg = self.0.core.options.get();
            runtime.dispatch_uploads(&self.0.users, &cfg, self.upload_slots(&cfg));
        }
    }

    /// Keeps an upload queued while its file is backing off for this user after repeated
    /// failures (see [`backoff`]). It does not take a slot meanwhile, and the peer sees it
    /// queued, with the time of the next attempt.
    async fn hold_failing_upload(&self, t: &Transfer, cancel: &CancellationToken) {
        let delay = {
            let mut runtime = self.runtime();
            if cancel.is_cancelled() {
                return;
            }
            let Some(delay) = runtime.backoff.delay(&t.username, &t.filename) else {
                return;
            };
            runtime.uploads.file_hold(t, true);
            let user_hold = runtime.backoff.user_held_until(&t.username);
            if let Some(entry) = runtime.active.get_mut(&t.id) {
                entry.file_hold = Timestamp::now().checked_add(delay).ok();
                entry.show_hold(user_hold);
            }
            delay
        };
        crate::profiling::UPLOADS_HELD.fetch_add(1, Ordering::Relaxed);
        crate::profiling::UPLOADS_HOLDING.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(username = %t.username, filename = %t.filename, delay_s = delay.as_secs(),
            "holding an upload that keeps failing");
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = tokio::time::sleep(delay) => {}
        }
        crate::profiling::UPLOADS_HOLDING.fetch_sub(1, Ordering::Relaxed);
        let mut runtime = self.runtime();
        runtime.uploads.file_hold(t, false);
        let user_hold = runtime.backoff.user_held_until(&t.username);
        if let Some(entry) = runtime.active.get_mut(&t.id) {
            entry.file_hold = None;
            entry.show_hold(user_hold);
        }
    }

    fn upload_grant(
        &self,
        id: &str,
        bytes: usize,
    ) -> (usize, Option<(tokio::time::Instant, CancellationToken)>) {
        let cfg = self.0.core.options.get();
        if !queue::has_group_speed_limit(&cfg) {
            return (bytes, None);
        }
        let mut runtime = self.runtime();
        let Runtime {
            uploads, bandwidth, ..
        } = &mut *runtime;
        // Read again under the lock so a stale grant cannot undo a reload.
        bandwidth.grant(&self.0.core.options.get(), uploads.group(id), bytes)
    }

    /// Sends a queued upload once it gets its slot. The peer still wants a file that waited
    /// or was being sent when the server session ended, and nothing about the peer failed:
    /// the upload then waits for the next login in the queue.
    async fn upload(
        &self,
        t: &Transfer,
        local: PathBuf,
        cancel: &CancellationToken,
        mut slot: oneshot::Receiver<()>,
    ) -> soulseek::Result<PathBuf> {
        loop {
            self.wait_for_login(cancel).await?;
            match self.send_upload(t, &local, cancel, slot).await {
                Err(Error::Disconnected | Error::InvalidState(_)) => {
                    slot = self.runtime().requeue_upload(t, cancel);
                }
                result => return result.map(|()| local),
            }
        }
    }

    /// One session's attempt of [`Self::upload`].
    async fn send_upload(
        &self,
        t: &Transfer,
        local: &Path,
        cancel: &CancellationToken,
        slot: oneshot::Receiver<()>,
    ) -> soulseek::Result<()> {
        let size = t.size;
        let filename = t.filename.clone();
        let mut options = self.callbacks(&t.id);
        let expected_path = local.to_owned();
        let shares = self.0.shares.clone();
        let input = UploadInput {
            size,
            factory: Box::new(move |_| {
                Box::pin(async move {
                    let file = tokio::task::spawn_blocking(move || {
                        let (path, size_now) =
                            shares.resolve_file(&filename).map_err(stream_error)?;
                        if path != expected_path || size_now != size {
                            return Err(Error::TransferStream(
                                "Shared file changed before upload began".into(),
                            ));
                        }
                        destination::open_shared(&path, size).map_err(Error::from)
                    })
                    .await
                    .map_err(task_error)??;
                    Ok(Box::new(tokio::fs::File::from_std(file)) as Box<dyn TransferInput>)
                })
            }),
        };
        let service = self.clone();
        let id = t.id.clone();
        let receiver = Mutex::new(Some(slot));
        options.slot_awaiter = Some(Arc::new(move |_| {
            let slot = receiver.locked().take();
            let cfg = service.0.core.options.get();
            {
                let mut runtime = service.runtime();
                runtime.uploads.ready(&id);
                runtime.dispatch_uploads(&service.0.users, &cfg, service.upload_slots(&cfg));
            }
            Box::pin(async move {
                slot.ok_or(Error::Cancelled)?
                    .await
                    .map_err(|_| Error::Cancelled)
            })
        }));
        // A limit may be enabled while this file is waiting or already sending.
        let service = self.clone();
        let id = t.id.clone();
        options.governor = Some(Arc::new(move |_, bytes| {
            let (granted, ready) = service.upload_grant(&id, bytes);
            Box::pin(async move {
                if let Some((deadline, changed)) = ready {
                    tokio::select! {
                        biased;
                        // A zero grant asks the wire client to retry with the new limit.
                        _ = changed.cancelled() => return 0,
                        _ = tokio::time::sleep_until(deadline) => {}
                    }
                }
                granted
            })
        }));
        // Cancelling tells the peer the upload was denied, after which it gives up on the
        // file. A daemon shutdown instead ends uploads by disconnecting, which tells the
        // peer nothing, so it still wants the file when the upload is requeued at startup.
        let wire = CancellationToken::new();
        let shutdown = &self.0.core.shutdown;
        let forward = async {
            cancel.cancelled().await;
            if !shutdown.is_cancelled() {
                wire.cancel();
            }
            std::future::pending::<()>().await
        };
        let send = async {
            self.0
                .core
                .client
                .enqueue_upload(&t.username, &t.filename, input, None, options, wire.clone())
                .await?
                .wait()
                .await
        };
        tokio::select! {
            result = send => result.map(|_| ()),
            () = forward => unreachable!(),
        }
    }

    async fn run_download(
        &self,
        t: Transfer,
        context: Arc<DownloadContext>,
        throttle: Arc<Semaphore>,
        cancel: CancellationToken,
    ) {
        let cfg = self.0.core.options.get();
        let retry = &cfg.downloads;
        let subdirectory = destination::derive(
            &cfg,
            &t,
            context.batch.as_ref(),
            context.search_text.as_deref(),
        );
        let mut next = t.next_attempt_at;
        loop {
            if let Some(at) = next.take() {
                tokio::select! {
                    _ = cancel.cancelled() => {},
                    _ = tokio::time::sleep(Duration::try_from(at - Timestamp::now()).unwrap_or_default()) => {},
                }
            }
            let result = match self.wait_for_login(&cancel).await {
                Ok(()) => {
                    let Some(size) = self.begin_attempt(&t.id) else {
                        return;
                    };
                    self.download(&t, size, &cfg, &subdirectory, &throttle, cancel.clone())
                        .await
                }
                Err(error) => Err(error),
            };
            if !cancel.is_cancelled()
                && !self.0.core.shutdown.is_cancelled()
                && let Err(error) = &result
                && retryable(error)
            {
                next = self.schedule_retry(&t.id, retry, error);
                if next.is_some() {
                    self.flush().await;
                    continue;
                }
            }
            self.finish(&t.id, result).await;
            return;
        }
    }

    async fn wait_for_login(&self, cancel: &CancellationToken) -> soulseek::Result<()> {
        let mut events = self.0.core.client.subscribe();
        while !self.0.core.client.state().is_logged_in() {
            tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                event = events.recv() => if matches!(event, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                    return Err(Error::Connection("Client event stream closed".into()));
                },
            }
        }
        if cancel.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    fn begin_attempt(&self, id: &str) -> Option<u64> {
        let mut runtime = self.runtime();
        let entry = runtime.active.get_mut(id)?;
        let t = &mut entry.transfer;
        t.attempts = t.attempts.saturating_add(1);
        t.next_attempt_at = None;
        t.error = None;
        t.place_in_queue = None;
        t.started_at = None;
        t.average_speed = 0.0;
        let size = t.size;
        entry.touch();
        Some(size)
    }

    fn schedule_retry(
        &self,
        id: &str,
        retry: &DownloadsConfig,
        error: &Error,
    ) -> Option<Timestamp> {
        let mut runtime = self.runtime();
        let entry = runtime.active.get_mut(id)?;
        let t = &mut entry.transfer;
        if t.attempts >= retry.retry_attempts.max(1) {
            return None;
        }
        let delay = retry
            .retry_delay
            .saturating_mul(1_u32 << t.attempts.saturating_sub(1).min(30))
            .min(retry.retry_max_delay);
        let at = Timestamp::now()
            .checked_add(delay)
            .unwrap_or(Timestamp::MAX);
        t.next_attempt_at = Some(at);
        t.state = TransferState::QueuedLocally;
        t.error = Some(error_text(error));
        entry.touch();
        Some(at)
    }

    async fn download(
        &self,
        t: &Transfer,
        expected: u64,
        cfg: &Config,
        subdir: &Path,
        throttle: &Semaphore,
        cancel: CancellationToken,
    ) -> soulseek::Result<PathBuf> {
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            permit = throttle.acquire() => permit.map_err(|_| Error::Cancelled)?,
        };
        let rejected = || Error::TransferRejected("Download source is blacklisted".into());
        if self.0.users.is_blacklisted(&t.username, None) {
            return Err(rejected());
        }
        if !self.0.core.options.get().blacklist.cidrs.is_empty() {
            let endpoint = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                endpoint = self.0.core.client.get_user_endpoint(&t.username) => endpoint?,
            };
            if self
                .0
                .users
                .is_blacklisted(&t.username, Some(endpoint.ip()))
            {
                return Err(rejected());
            }
        }
        let settings = &cfg.downloads;
        let mode = destination::mode(&settings.file_mode)?;
        let resume = settings.resume;
        let root = PathBuf::from(&settings.incomplete_directory);
        let known = (expected != 0).then(|| {
            Arc::new(destination::Partial::new(
                root.clone(),
                &t.username,
                &t.filename,
                expected,
            ))
        });
        let offset = if let Some(partial) = &known {
            let partial = partial.clone();
            tokio::task::spawn_blocking(move || partial.offset(resume, expected))
                .await
                .map_err(task_error)??
        } else {
            0
        };
        let remote = t.filename.clone();
        let username = t.username.clone();
        let service = self.clone();
        let id = t.id.clone();
        let partial = known.clone();
        let incomplete = root.clone();
        let (file_task, file_done) = oneshot::channel::<()>();
        let output: OutputFactory = Box::new(move || {
            Box::pin(async move {
                let size = {
                    let runtime = service.runtime();
                    let entry = runtime.active.get(&id).ok_or(Error::Cancelled)?;
                    if entry.remote_size_invalid {
                        return Err(Error::TransferStream("Remote file is too large".into()));
                    }
                    entry.transfer.size
                };
                let (file, done) = tokio::task::spawn_blocking(move || {
                    let file = match partial {
                        Some(partial) => partial.open(offset),
                        None => {
                            destination::Partial::new(incomplete, &username, &remote, size).open(0)
                        }
                    }?;
                    Ok::<_, io::Error>((file, file_task))
                })
                .await
                .map_err(task_error)??;
                Ok(Box::new(destination::PartialOutput::new(file, done))
                    as Box<dyn TransferOutput>)
            })
        });
        let transfer_cancel = cancel.clone();
        let outcome = async move {
            let handle = {
                let _permit = permit;
                self.0
                    .core
                    .client
                    .enqueue_download(
                        &t.username,
                        &t.filename,
                        output,
                        (expected != 0).then_some(expected),
                        offset,
                        None,
                        self.callbacks(&t.id),
                        transfer_cancel,
                    )
                    .await?
            };
            handle.wait().await
        };
        let result = outcome.await;
        let _ = file_done.await;
        let completed = result?;
        if cancel.is_cancelled() && !self.0.core.shutdown.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let partial = known.unwrap_or_else(|| {
            Arc::new(destination::Partial::new(
                root,
                &t.username,
                &t.filename,
                completed.size,
            ))
        });
        let downloads = PathBuf::from(&settings.directory);
        let subdir = subdir.to_owned();
        let overwrite = settings.on_conflict == OnConflict::Overwrite;
        tokio::task::spawn_blocking(move || {
            partial.finish(&downloads, &subdir, completed.size, overwrite, mode)
        })
        .await
        .map_err(task_error)?
        .map_err(Error::from)
    }

    fn callbacks(&self, id: &str) -> TransferOptions {
        let id: Arc<str> = Arc::from(id);
        let state_id = id.clone();
        let states = self.clone();
        let progress = self.clone();
        TransferOptions {
            state_changed: Some(Arc::new(move |_, wire| states.update(&state_id, wire))),
            progress_updated: Some(Arc::new(move |_, wire| progress.update(&id, wire))),
            ..TransferOptions::default()
        }
    }

    fn update(&self, id: &str, wire: &soulseek::Transfer) {
        let mut runtime = self.runtime();
        let Some(entry) = runtime.active.get_mut(id) else {
            return;
        };
        let state = state_from_bits(wire.state.0);
        // Changes to these are persisted on the next flush; byte progress waits.
        let tracked = |e: &Active| {
            let t = &e.transfer;
            (
                t.state,
                t.enqueued_at,
                t.started_at,
                t.size,
                e.offset,
                e.remote_size_invalid,
            )
        };
        let before = tracked(entry);
        let t = &mut entry.transfer;
        let progress = (t.bytes_transferred, t.average_speed);
        // A transport completion is not a daemon completion: downloads still
        // need to move the file, and failed attempts can be retried.
        if !state.is_complete() {
            t.state = state;
        }
        if (state == TransferState::QueuedRemotely
            || t.direction == TransferDirection::Upload && state == TransferState::QueuedLocally)
            && t.enqueued_at.is_none()
        {
            t.enqueued_at = Some(Timestamp::now());
        }
        if t.started_at.is_none() {
            t.started_at = wire
                .start_time
                .and_then(|time| Timestamp::try_from(time).ok());
        }
        entry.remote_size_invalid = wire.size > i64::MAX as u64;
        if !entry.remote_size_invalid {
            t.size = wire.size;
        }
        t.bytes_transferred = wire
            .bytes_transferred
            .min(i64::MAX as u64)
            .max(wire.start_offset);
        t.average_speed = wire.average_speed;
        entry.offset = wire.start_offset;
        let t = &entry.transfer;
        if before != tracked(entry) {
            entry.touch();
        } else if progress != (t.bytes_transferred, t.average_speed) {
            // Pure byte progress: persisted less often, published on the next flush.
            entry.progress = true;
            entry.changed = true;
        }
    }

    async fn finish(&self, id: &str, result: soulseek::Result<PathBuf>) {
        let (transfer, last, ban) = {
            let cfg = self.0.core.options.get();
            let mut runtime = self.runtime();
            let Some(entry) = runtime.active.get_mut(id) else {
                return;
            };
            if result.is_err() && self.0.core.shutdown.is_cancelled() && !entry.user_cancelled {
                entry.done.cancel();
                return;
            }
            let t = &mut entry.transfer;
            let aborted = peer_aborted(t.state, &result);
            let (disposition, reason) = match &result {
                Ok(_) => (TransferState::Succeeded, None),
                Err(Error::Cancelled) if entry.dropped => {
                    (TransferState::Cancelled, Some(DROPPED_ERROR.to_owned()))
                }
                Err(error) => (failure_state(error), Some(error_text(error))),
            };
            t.state = disposition;
            t.error = reason;
            t.ended_at = Some(Timestamp::now());
            t.next_attempt_at = None;
            t.place_in_queue = None;
            t.refresh_derived(Timestamp::now());
            let transfer = t.clone();
            entry.touch();
            let offset = entry.offset;
            crate::profiling::transfer_ended(transfer.direction, disposition);
            if transfer.direction == TransferDirection::Upload {
                runtime.uploads.release(id);
                runtime.history.record(&transfer);
                runtime.backoff.record(
                    &transfer,
                    offset,
                    aborted,
                    local_failure(&result),
                    peer_dropped(&result),
                );
                if runtime.backoff.refused(&transfer.username) {
                    runtime.drop_queued_uploads(&transfer.username);
                }
                runtime.dispatch_uploads(&self.0.users, &cfg, self.upload_slots(&cfg));
            }
            let completed = &mut runtime.completed[direction_index(transfer.direction)];
            if disposition == TransferState::Succeeded {
                completed.succeeded += 1;
                completed.bytes += match transfer.direction {
                    // Upload progress includes the prefix the peer already had.
                    TransferDirection::Upload => transfer.bytes_transferred.saturating_sub(offset),
                    TransferDirection::Download => transfer.bytes_transferred,
                };
            } else {
                completed.failed += 1;
            }
            let directory = destination::remote_directory(&transfer.filename);
            let last = transfer.direction == TransferDirection::Download
                && result.is_ok()
                && !runtime.active.values().any(|entry| {
                    let t = &entry.transfer;
                    t.direction == TransferDirection::Download
                        && !t.state.is_complete()
                        && t.username == transfer.username
                        && destination::remote_directory(&t.filename) == directory
                });
            let ban = transfer.direction == TransferDirection::Upload
                && disposition != TransferState::Succeeded
                && self.loop_ban_due(&runtime, &cfg, &transfer.username);
            (transfer, last, ban)
        };
        self.flush().await;
        log_outcome(&transfer, &result);
        if ban {
            self.ban_looping_user(transfer.username.clone());
        }
        if let Ok(local) = result {
            self.raise_completed(transfer, local, last);
        }
    }

    fn raise_completed(&self, transfer: Transfer, local: PathBuf, last: bool) {
        let directory = last.then(|| DirectoryComplete {
            local_directory: local
                .parent()
                .unwrap_or(&local)
                .to_string_lossy()
                .into_owned(),
            remote_directory: destination::remote_directory(&transfer.filename).into(),
            username: transfer.username.clone(),
        });
        let file = FileComplete {
            local_filename: local.to_string_lossy().into_owned(),
            remote_filename: transfer.filename.clone(),
            transfer,
        };
        self.0.events.raise(match file.transfer.direction {
            TransferDirection::Upload => EventData::UploadFileComplete(file),
            TransferDirection::Download => EventData::DownloadFileComplete(file),
        });
        if let Some(directory) = directory {
            self.0
                .events
                .raise(EventData::DownloadDirectoryComplete(directory));
        }
    }

    /// Publishes changed transfers and persists due changes: state changes now, byte
    /// progress every [`PROGRESS_PERSIST_INTERVAL`]. Drops ended transfers once persisted.
    async fn flush(&self) {
        self.flush_with(false).await;
    }

    /// [`Self::flush`]; with `all`, persists all pending progress too (shutdown).
    async fn flush_with(&self, all: bool) {
        let _write = self.0.writes.lock().await;
        let mut finished = Vec::new();
        let (updates, directions) = {
            let mut runtime = self.runtime();
            let bus = &self.0.core.bus;
            let publish = bus.wants(Topic::Transfers);
            let (instant, now) = (Instant::now(), Timestamp::now());
            let mut changed = Vec::new();
            let mut updates = Vec::new();
            let mut directions = [false; 2];
            for entry in runtime.active.values_mut() {
                if !entry.stored {
                    continue;
                }
                if std::mem::take(&mut entry.changed) && publish {
                    changed.push(entry.current(now));
                }
                let due = entry.dirty
                    || entry.progress
                        && (all
                            || instant.duration_since(entry.persisted_at)
                                >= PROGRESS_PERSIST_INTERVAL);
                if !due {
                    continue;
                }
                entry.dirty = false;
                entry.progress = false;
                entry.persisted_at = instant;
                let transfer = &entry.transfer;
                if transfer.state.is_complete() {
                    finished.push(transfer.id.clone());
                }
                directions[direction_index(transfer.direction)] = true;
                updates.push(transfer.clone());
            }
            if !changed.is_empty() {
                // In list order, and under the runtime lock so that a snapshot taken
                // concurrently is exactly before or after this batch.
                sort_listed(&mut changed);
                bus.publish(&LiveEvent::TransferUpdated(changed));
            }
            (updates, directions)
        };
        if updates.is_empty() {
            return;
        }
        let saved = store::save(self.database(), updates).await;
        for direction in [TransferDirection::Download, TransferDirection::Upload] {
            if directions[direction_index(direction)] {
                self.wrote(direction);
            }
        }
        if let Err(error) = saved {
            tracing::warn!(%error, "could not persist transfer updates");
            let mut runtime = self.runtime();
            for id in finished {
                if let Some(entry) = runtime.active.get(&id) {
                    entry.done.cancel();
                }
            }
            for entry in runtime.active.values_mut() {
                entry.dirty |= entry.stored;
            }
            return;
        }
        let mut runtime = self.runtime();
        for id in finished {
            // A cancel/remove request can update a snapshot while the write is running.
            if runtime
                .active
                .get(&id)
                .is_some_and(|entry| !entry.dirty && !entry.progress)
            {
                runtime.remove(&id);
            }
        }
    }

    /// The transfers the daemon is working on, for the `transfers` topic snapshot, with
    /// the bus sequence number they include.
    pub(crate) fn snapshot(&self) -> (u64, Vec<Transfer>) {
        // Batches are published under the runtime lock (see `flush_with`).
        let runtime = self.runtime();
        let seq = self.0.core.bus.seq();
        let now = Timestamp::now();
        let mut transfers = runtime
            .active
            .values()
            .filter(|entry| entry.stored)
            .map(|entry| entry.current(now))
            .collect::<Vec<_>>();
        drop(runtime);
        sort_listed(&mut transfers);
        (seq, transfers)
    }

    /// Tells `transfers` subscribers that these transfers left the list.
    fn publish_removed(&self, ids: Vec<String>) {
        if !ids.is_empty() {
            self.0
                .core
                .bus
                .publish_with(Topic::Transfers, || LiveEvent::TransferRemoved { ids });
        }
    }

    fn overlay(&self, transfers: &mut [Transfer]) {
        let now = Timestamp::now();
        let runtime = self.runtime();
        for transfer in transfers {
            if let Some(entry) = runtime.active.get(&transfer.id) {
                let removed = transfer.removed;
                *transfer = entry.current(now);
                transfer.removed |= removed;
            }
        }
    }

    /// Records a write to the stored `direction` list. Call it after every store write, even
    /// one that failed: a list read that raced the write is then not tagged as current.
    fn wrote(&self, direction: TransferDirection) {
        self.0.list_revisions[direction_index(direction)].fetch_add(1, Ordering::SeqCst);
    }

    /// Live rows need fresh elapsed time, progress and queue positions on each poll.
    fn idle_list_revision(&self, direction: TransferDirection, user: Option<&str>) -> Option<u64> {
        let runtime = self.runtime();
        let live = runtime.active.values().any(|entry| {
            entry.transfer.direction == direction
                && user.is_none_or(|user| entry.transfer.username == user)
        });
        (!live).then(|| self.0.list_revisions[direction_index(direction)].load(Ordering::SeqCst))
    }

    async fn list(
        &self,
        direction: TransferDirection,
        filter: store::ListFilter,
    ) -> anyhow::Result<Vec<Transfer>> {
        self.ready().await?;
        let include_removed = filter.include_removed;
        let database = self.list_database(&filter);
        let mut transfers = store::list(database, direction, filter).await?;
        self.overlay(&mut transfers);
        if !include_removed {
            transfers.retain(|t| !t.removed);
        }
        Ok(transfers)
    }

    /// The next `limit` rows of the unpaged list (see [`store::list_part`]).
    async fn list_part(
        &self,
        direction: TransferDirection,
        filter: store::ListFilter,
        limit: usize,
    ) -> anyhow::Result<(Vec<Transfer>, Option<i64>)> {
        let include_removed = filter.include_removed;
        let (mut transfers, next) =
            store::list_part(self.database(), direction, filter, limit).await?;
        self.overlay(&mut transfers);
        if !include_removed {
            transfers.retain(|t| !t.removed);
        }
        Ok((transfers, next))
    }

    async fn summary(
        &self,
        direction: TransferDirection,
        filter: store::ListFilter,
    ) -> anyhow::Result<Vec<TransferStateCount>> {
        self.ready().await?;
        store::summary(self.list_database(&filter), direction, filter).await
    }

    async fn find(
        &self,
        direction: TransferDirection,
        id: String,
    ) -> anyhow::Result<Option<Transfer>> {
        self.ready().await?;
        let mut transfer = store::find(self.database(), direction, id).await?;
        if let Some(transfer) = &mut transfer {
            self.overlay(std::slice::from_mut(transfer));
        }
        Ok(transfer)
    }

    async fn batch(&self, id: String) -> anyhow::Result<Option<Batch>> {
        self.ready().await?;
        let mut batch = store::batch(self.database(), id).await?;
        if let Some(batch) = batch.as_mut() {
            self.overlay(&mut batch.transfers);
        }
        Ok(batch)
    }

    async fn cancel(
        &self,
        direction: TransferDirection,
        id: String,
        remove: bool,
    ) -> anyhow::Result<()> {
        self.ready().await?;
        let active = {
            let mut runtime = self.runtime();
            let done = runtime
                .active
                .get_mut(&id)
                .filter(|entry| entry.transfer.direction == direction)
                .map(|entry| {
                    entry.user_cancelled = true;
                    entry.cancel.cancel();
                    entry.transfer.removed |= remove;
                    if remove {
                        entry.touch();
                    }
                    entry.done.clone()
                });
            if done.is_some()
                && direction == TransferDirection::Upload
                && runtime.uploads.group(&id).is_none()
            {
                runtime.uploads.release(&id);
            }
            done
        };
        // A transfer that is no longer active only needs the (optional) removal.
        if let Some(done) = active {
            done.cancelled().await;
        }
        if remove {
            let removed = store::remove(self.database(), direction, Some(id)).await;
            self.wrote(direction);
            let removed = removed?;
            self.publish_removed(removed);
        }
        Ok(())
    }

    async fn download_position(&self, t: &Transfer) -> soulseek::Result<u32> {
        let inactive = || {
            Error::TransferNotFound(format!(
                "A download of {} from user {} is not active",
                t.filename, t.username
            ))
        };
        let (attempt, cancel) = self
            .runtime()
            .active
            .get(&t.id)
            .filter(|entry| !entry.transfer.state.is_complete())
            .map(|entry| (entry.transfer.attempts, entry.cancel.clone()))
            .ok_or_else(inactive)?;
        let pos = self
            .0
            .core
            .client
            .get_download_place_in_queue(&t.username, &t.filename, cancel)
            .await?;
        let mut runtime = self.runtime();
        let entry = runtime
            .active
            .get_mut(&t.id)
            .filter(|entry| {
                entry.transfer.attempts == attempt && !entry.transfer.state.is_complete()
            })
            .ok_or_else(inactive)?;
        entry.transfer.place_in_queue = Some(pos);
        entry.touch();
        Ok(pos)
    }
}

impl DownloadContext {
    fn new(app: &AppState, batch: Option<Batch>) -> Self {
        let search_text = batch
            .as_ref()
            .and_then(|b| b.search_id.as_deref())
            .and_then(|id| app.services.search.search_text(id));
        Self { batch, search_text }
    }
}

fn new_transfer(
    direction: TransferDirection,
    username: &str,
    filename: String,
    size: u64,
    batch_id: Option<String>,
) -> Transfer {
    Transfer {
        id: Uuid::new_v4().to_string(),
        batch_id,
        username: username.into(),
        direction,
        filename,
        root: None,
        size,
        state: TransferState::QueuedLocally,
        requested_at: Timestamp::now(),
        enqueued_at: None,
        started_at: None,
        ended_at: None,
        place_in_queue: None,
        error: None,
        attempts: 0,
        next_attempt_at: None,
        removed: false,
        bytes_transferred: 0,
        average_speed: 0.0,
        bytes_remaining: size,
        percent_complete: 0.0,
        elapsed_ms: None,
        remaining_ms: None,
    }
}

/// Sorts transfers in list order.
fn sort_listed(transfers: &mut [Transfer]) {
    transfers.sort_unstable_by(|a, b| (a.requested_at, &a.id).cmp(&(b.requested_at, &b.id)));
}

fn direction_index(direction: TransferDirection) -> usize {
    match direction {
        TransferDirection::Download => 0,
        TransferDirection::Upload => 1,
    }
}

fn is_queued(state: TransferState) -> bool {
    state == TransferState::Requested || state.is_queued()
}

fn is_running(state: TransferState) -> bool {
    matches!(
        state,
        TransferState::Initializing | TransferState::InProgress
    )
}

fn task_error(error: tokio::task::JoinError) -> Error {
    Error::Io(std::io::Error::other(error))
}

fn stream_error(error: impl std::fmt::Display) -> Error {
    Error::TransferStream(error.to_string())
}

fn retryable(error: &Error) -> bool {
    matches!(
        error,
        Error::Connection(_)
            | Error::Disconnected
            | Error::Timeout(_)
            | Error::NoResponse(_)
            | Error::UserOffline(_)
            | Error::InvalidState(_)
            | Error::UserEndPoint(_)
            | Error::TransferReportedFailed(_)
    )
}

/// Whether an upload failed on this side (the shared file, the server connection), not
/// because of the peer: such failures do not count toward holding the user.
fn local_failure(result: &soulseek::Result<PathBuf>) -> bool {
    let bad_offset = matches!(result, Err(Error::Transfer(message))
        if message.starts_with(BAD_OFFSET_FAILURE));
    !bad_offset
        && !matches!(
            result,
            Ok(_)
                | Err(Error::Timeout(_)
                    | Error::Connection(_)
                    | Error::UserOffline(_)
                    | Error::UserNotFound(_)
                    | Error::UserEndPoint(_)
                    | Error::NoResponse(_)
                    | Error::TransferRejected(_)
                    | Error::TransferReportedFailed(_))
        )
}

/// Whether a failed upload was the peer accepting it and then closing the file connection
/// before asking for any data (instead of sending the resume offset). Only this counts
/// towards the automatic ban: it is what broken or abusive clients loop on, while failing
/// to reach the peer, a refusal, a timeout, a dropped connection mid-file (a bad link, on
/// either side) and errors reading the file here can all happen to well-behaved users.
fn peer_aborted(prior: TransferState, result: &soulseek::Result<PathBuf>) -> bool {
    matches!(
        (prior, result),
        (TransferState::Initializing, Err(Error::Connection(message)))
            if message.starts_with(UPLOAD_OFFSET_FAILURE)
    )
}

/// Whether the peer refused an upload as "Cancelled": it no longer has that download.
fn peer_dropped(result: &soulseek::Result<PathBuf>) -> bool {
    // The client words it "Transfer rejected: <reason>" (`client::transfers::rejected`).
    matches!(result, Err(Error::TransferRejected(message))
        if message.strip_prefix("Transfer rejected: ").is_some_and(|reason| reason.eq_ignore_ascii_case("Cancelled")))
}

/// The error of a queued upload cancelled because the peer refused others as no longer
/// wanted (see [`Runtime::drop_queued_uploads`]).
const DROPPED_ERROR: &str = "The user no longer wants this file";

/// How the client words a peer closing the file connection before the resume offset
/// (`soulseek::client::transfers::stream::upload`).
const UPLOAD_OFFSET_FAILURE: &str = "Could not read the upload resume offset";

/// How the client words a peer asking to resume past the end of the file (same place).
const BAD_OFFSET_FAILURE: &str = "Requested start offset";

fn failure_state(error: &Error) -> TransferState {
    match error {
        Error::Cancelled => TransferState::Cancelled,
        Error::Timeout(_) | Error::NoResponse(_) => TransferState::TimedOut,
        Error::TransferRejected(_) => TransferState::Rejected,
        Error::TransferSizeMismatch { .. } => TransferState::Aborted,
        _ => TransferState::Errored,
    }
}

/// One log line per finished transfer: successes and cancellations at info, failures at
/// warn with the reason, so failed uploads can be found in the log.
fn log_outcome(t: &Transfer, result: &soulseek::Result<PathBuf>) {
    let direction = t.direction.as_str();
    let username = t.username.as_str();
    let filename = t.filename.as_str();
    match result {
        Ok(_) => tracing::info!(
            direction,
            username,
            filename,
            bytes = t.bytes_transferred,
            speed_kib = (t.average_speed / 1024.0).round(),
            "{direction} succeeded"
        ),
        Err(Error::Cancelled) => {
            tracing::info!(direction, username, filename, "{direction} cancelled")
        }
        Err(error) => tracing::warn!(
            direction,
            username,
            filename,
            bytes = t.bytes_transferred,
            size = t.size,
            %error,
            "{direction} failed"
        ),
    }
}

/// A failed transfer's error as shown and stored: the message, with peer addresses masked
/// as stored, so the live and stored error agree. The transfer is listed under its user,
/// so an offline user is not named (and is counted as one error in the reports).
fn error_text(error: &Error) -> String {
    match error {
        Error::UserOffline(_) => OFFLINE_ERROR.to_owned(),
        _ => store::mask_addresses(&error.to_string()).into_owned(),
    }
}

/// The stored error of a transfer whose user was offline (`migrations/offline_errors.sql`
/// rewrote the older, per-user messages to it).
const OFFLINE_ERROR: &str = "User was offline";

#[cfg(test)]
mod tests {
    use super::*;

    /// A test config that keeps the daemon off the network.
    pub(super) const OFFLINE: &str = "[soulseek]\nconnect = false\n";

    /// The transfer service of a test app on a new data directory, ready but not started.
    pub(super) async fn test_service(
        config: &str,
    ) -> (TransferService, AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::bootstrap::test_app(dir.path(), config, &[])
            .await
            .unwrap();
        let service = app.services.transfers.clone();
        service.0.ready.send_replace(Some(Ok(())));
        (service, app, dir)
    }

    fn upload(filename: &str) -> Transfer {
        new_transfer(TransferDirection::Upload, "peer", filename.into(), 1, None)
    }

    #[test]
    fn finished_entry_does_not_block_or_unindex_a_re_request() {
        let file = r"Music\a.flac";
        let mut runtime = Runtime::default();
        let mut first = upload(file);
        first.ended_at = Some(Timestamp::now());
        first.state = TransferState::Succeeded;
        let first_id = first.id.clone();
        runtime.insert(first, CancellationToken::new(), None, true);
        assert!(runtime.has(TransferDirection::Upload, "peer", file));
        assert!(!runtime.has_unfinished(TransferDirection::Upload, "peer", file));

        let second = upload(file);
        let second_id = second.id.clone();
        runtime.insert(second, CancellationToken::new(), None, false);
        assert!(runtime.has_unfinished(TransferDirection::Upload, "peer", file));

        // Dropping the lingering finished entry keeps the live one indexed.
        runtime.remove(&first_id);
        assert!(runtime.has_unfinished(TransferDirection::Upload, "peer", file));
        runtime.remove(&second_id);
        assert!(!runtime.has(TransferDirection::Upload, "peer", file));
        assert!(runtime.files[direction_index(TransferDirection::Upload)].is_empty());
    }

    #[test]
    fn a_resume_offset_past_the_end_is_the_peers_fault() {
        let failed = |error: Error| local_failure(&Err(error));
        assert!(!failed(Error::Transfer(format!(
            "{BAD_OFFSET_FAILURE} of 10 bytes exceeds file length of 5 bytes"
        ))));
        assert!(failed(Error::Transfer("The transfer task ended".into())));
    }

    #[tokio::test]
    async fn an_ended_download_can_be_enqueued_again_at_once() {
        let (service, _app, _dir) = test_service(OFFLINE).await;
        let filename = r"Music\a.flac";
        let mut t = new_transfer(
            TransferDirection::Download,
            "peer",
            filename.into(),
            1,
            None,
        );
        t.place_in_queue = Some(5);
        store::insert(service.database(), vec![t.clone()])
            .await
            .unwrap();
        // As `finish` leaves it, before the write that drops the entry.
        t.state = TransferState::Errored;
        t.ended_at = Some(Timestamp::now());
        {
            let mut runtime = service.runtime();
            runtime.insert(t.clone(), CancellationToken::new(), None, true);
            runtime.active.get_mut(&t.id).unwrap().touch();
        }
        let file = DownloadFile {
            filename: filename.into(),
            size: 1,
        };
        let enqueued = service
            .enqueue_downloads("peer".into(), vec![file], None, DownloadContext::default())
            .await
            .unwrap();
        assert!(enqueued.failed.is_empty(), "{:?}", enqueued.failed);
        let listed = store::list(
            service.database(),
            TransferDirection::Download,
            store::ListFilter::default(),
        );
        let listed = listed.await.unwrap();
        assert_eq!(listed.len(), 1, "the old row is replaced");
        assert_ne!(listed[0].id, t.id);
    }

    #[tokio::test]
    async fn a_finished_download_has_no_place_in_the_queue() {
        let (service, _app, _dir) = test_service(OFFLINE).await;
        let mut t = new_transfer(TransferDirection::Download, "peer", "a".into(), 1, None);
        t.place_in_queue = Some(5);
        let id = t.id.clone();
        store::insert(service.database(), vec![t.clone()])
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        service.runtime().insert(t, cancel, None, true);
        service.finish(&id, Ok(PathBuf::from("a"))).await;
        let found = service.find(TransferDirection::Download, id).await.unwrap();
        let found = found.unwrap();
        assert_eq!(found.state, TransferState::Succeeded);
        assert_eq!(found.place_in_queue, None);
    }

    #[tokio::test]
    async fn completed_uploads_count_only_bytes_sent_after_resume() {
        let (service, _app, _dir) = test_service(OFFLINE).await;
        for (name, offset, total) in [("fresh", 0, 100), ("partial", 90, 110), ("full", 100, 110)] {
            let mut t = upload(name);
            t.size = 100;
            t.bytes_transferred = t.size;
            let id = t.id.clone();
            service.store_upload(t.clone()).await.unwrap();
            {
                let mut runtime = service.runtime();
                runtime.insert(t, CancellationToken::new(), None, true);
                runtime.active.get_mut(&id).unwrap().offset = offset;
            }
            service.finish(&id, Ok(name.into())).await;
            assert_eq!(service.metrics().uploads.completed.bytes, total);
        }
        assert_eq!(service.metrics().uploads.completed.succeeded, 3);
    }

    #[tokio::test]
    async fn running_upload_picks_up_the_first_group_limit_and_its_removal() {
        let (service, app, _dir) = test_service(OFFLINE).await;
        let t = upload("track");
        {
            let mut runtime = service.runtime();
            let mut slot = runtime.uploads.push(&t, CancellationToken::new());
            runtime.uploads.ready(&t.id);
            runtime.dispatch_uploads(&app.services.users, &service.0.core.options.get(), 1);
            slot.try_recv().unwrap();
        }
        assert_eq!(service.upload_grant(&t.id, 8192).0, 8192);
        for (limit, expected) in [(10, 1024), (20, 2048), (0, 8192)] {
            service
                .0
                .core
                .options
                .patch(serde_json::json!({"groups":{"default":{"speed_limit":limit}}}))
                .await
                .unwrap();
            assert_eq!(service.upload_grant(&t.id, 8192).0, expected);
        }
    }

    #[tokio::test]
    async fn recovered_upload_waits_out_its_file_hold_without_using_a_slot() {
        let (service, _app, _dir) = test_service(OFFLINE).await;
        let t = upload("track");
        let id = t.id.clone();
        let cancel = CancellationToken::new();
        let slot = {
            let mut runtime = service.runtime();
            let mut failed = t.clone();
            failed.state = TransferState::Errored;
            for _ in 0..2 {
                runtime.backoff.record(&failed, 0, false, false, false);
            }
            let slot = runtime.uploads.push(&t, cancel.clone());
            runtime.insert(t.clone(), cancel.clone(), None, true);
            slot
        };
        let recovery = service.resume_upload(t, cancel.clone(), slot);
        tokio::pin!(recovery);
        assert!(futures::poll!(&mut recovery).is_pending());
        assert!(
            service.runtime().active[&id]
                .transfer
                .next_attempt_at
                .is_some()
        );
        let metrics = service.metrics();
        assert_eq!(metrics.upload_slots.used, 0);
        assert_eq!(metrics.uploads.queued.files, 1);
        assert_eq!(service.runtime().uploads_for_limits("peer").count(), 1);
        cancel.cancel();
        // The recovery future hasn't run cleanup yet.
        let queued = service.metrics().uploads.queued;
        assert_eq!((queued.files, queued.users, queued.bytes), (0, 0, 0));
        assert_eq!(service.runtime().uploads_for_limits("peer").count(), 0);
        recovery.await;
    }

    /// Accepts the client's connection to `server` and its login, keeping it open.
    async fn accept_login(server: &tokio::net::TcpListener) -> tokio::net::TcpStream {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = server.accept().await.unwrap();
        let length = stream.read_u32_le().await.unwrap();
        stream
            .read_exact(&mut vec![0; length as usize])
            .await
            .unwrap();
        // Code 1: success, then an empty greeting, address, password hash and no supporter.
        let mut login = [0; 4 + 18];
        login[0] = 18;
        login[4] = 1;
        login[8] = 1;
        stream.write_all(&login).await.unwrap();
        stream
    }

    #[tokio::test]
    async fn uploads_wait_in_the_queue_while_the_server_is_gone() {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = format!(
            "{OFFLINE}listen_address = '127.0.0.1'\nlisten_port = {}\n[uploads]\nslots = 1\n",
            free.local_addr().unwrap().port()
        );
        drop(free);
        let (service, _app, _dir) = test_service(&config).await;
        let client = &service.0.core.client;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let login = || async {
            let connect = async {
                let connected = client.connect("127.0.0.1", port, "me", "password");
                connected.await.unwrap();
            };
            let login = async { tokio::join!(accept_login(&server), connect).0 };
            // A login that never completes must fail the test, not hang it.
            tokio::time::timeout(Duration::from_secs(5), login)
                .await
                .unwrap()
        };
        let uploads = ["sending", "waiting"].map(upload);
        for t in &uploads {
            let cancel = CancellationToken::new();
            let slot = {
                let mut runtime = service.runtime();
                runtime.insert(t.clone(), cancel.clone(), None, false);
                runtime.uploads.push(t, cancel.clone())
            };
            let (service, t) = (service.clone(), t.clone());
            tokio::spawn(async move { service.run_upload(t, "file".into(), cancel, slot).await });
        }
        // How many uploads have their slot, and how many wait for it.
        let reaches = |used: u32, ready: usize| {
            let service = &service;
            let reached = async move {
                while {
                    let runtime = service.runtime();
                    (runtime.uploads.slots_used(), runtime.uploads.ready_files()) != (used, ready)
                } {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), reached)
        };
        // More often than uploads to a peer may fail before the peer is held.
        for _ in 0..7 {
            let session = login().await;
            // The first asks the server for the peer's address and gets no answer.
            reaches(1, 1).await.unwrap();
            drop(session);
            reaches(0, 0).await.unwrap();
            let runtime = service.runtime();
            assert!(runtime.backoff.user_delay("peer").is_none());
            for t in &uploads {
                let t = &runtime.active[&t.id].transfer;
                assert_eq!(
                    (t.state, t.error.as_deref()),
                    (TransferState::QueuedLocally, None)
                );
            }
        }
        let place = |t: &Transfer| service.place_in_queue("peer", &t.filename);
        assert_eq!(uploads.each_ref().map(place), [Some(0), Some(1)]);
    }

    #[test]
    fn overlapping_upload_holds_keep_the_later_deadline_until_both_clear() {
        let mut runtime = Runtime::default();
        let t = upload("track");
        let id = t.id.clone();
        runtime.insert(t, CancellationToken::new(), None, true);
        let entry = runtime.active.get_mut(&id).unwrap();
        let early = Timestamp::now();
        let late = early
            .checked_add(std::time::Duration::from_secs(60))
            .unwrap();
        entry.file_hold = Some(early);
        entry.show_hold(Some(late));
        assert_eq!(entry.transfer.next_attempt_at, Some(late));
        entry.show_hold(None);
        assert_eq!(entry.transfer.next_attempt_at, Some(early));
        entry.file_hold = Some(late);
        entry.show_hold(Some(early));
        assert_eq!(entry.transfer.next_attempt_at, Some(late));
        entry.file_hold = None;
        entry.show_hold(Some(early));
        assert_eq!(entry.transfer.next_attempt_at, Some(early));
        entry.show_hold(None);
        assert_eq!(entry.transfer.next_attempt_at, None);
    }

    #[test]
    fn refusals_drop_the_queue_and_holds_show_on_queued_files() {
        let mut runtime = Runtime::default();
        let mut ids = Vec::new();
        for (file, state) in [
            ("queued", TransferState::QueuedLocally),
            ("sending", TransferState::InProgress),
        ] {
            let mut t = upload(file);
            t.state = state;
            ids.push(t.id.clone());
            let cancel = CancellationToken::new();
            if file == "queued" {
                drop(runtime.uploads.push(&t, cancel.clone()));
            }
            runtime.insert(t, cancel, None, true);
        }
        let entry = |runtime: &Runtime, i: usize| {
            let e = &runtime.active[&ids[i]];
            (
                e.transfer.next_attempt_at,
                e.cancel.is_cancelled(),
                e.dropped,
            )
        };

        // Five refusals hold the user; the queued file shows when the hold ends.
        // As `soulseek::client::transfers::rejected` words a peer's refusal.
        let refused = |reason: &str| {
            Err(Error::TransferRejected(format!(
                "Transfer rejected: {reason}"
            )))
        };
        assert!(peer_dropped(&refused("Cancelled")));
        assert!(!peer_dropped(&refused("Queued")));
        assert!(!peer_dropped(&Err(Error::TransferRejected(
            "Cancelled".into()
        ))));
        for n in 0..5 {
            let mut t = upload(&format!("gone{n}"));
            t.state = TransferState::Rejected;
            runtime.backoff.record(&t, 0, false, false, n < 2);
        }
        runtime.show_user_holds();
        let until = runtime.backoff.user_held_until("peer");
        assert!(until.is_some());
        assert_eq!(entry(&runtime, 0), (until, false, false));
        assert_eq!(entry(&runtime, 1), (None, false, false), "not queued");

        // The third refusal drops the queued file but not the one being sent.
        assert!(!runtime.backoff.refused("peer"));
        let mut t = upload("gone");
        t.state = TransferState::Rejected;
        runtime.backoff.record(&t, 0, false, false, true);
        assert!(runtime.backoff.refused("peer"));
        runtime.drop_queued_uploads("peer");
        assert!(entry(&runtime, 0).1 && entry(&runtime, 0).2);
        assert_eq!(entry(&runtime, 1), (None, false, false));

        // Once the hold is gone, so is the time shown.
        runtime.backoff.forget("peer");
        runtime.show_user_holds();
        assert_eq!(entry(&runtime, 0).0, None);
    }

    /// The `transfer_updated` batches of the published events (other events fail).
    fn batches(
        events: &mut tokio::sync::broadcast::Receiver<crate::realtime::Published>,
    ) -> Vec<Vec<Transfer>> {
        let mut batches = Vec::new();
        while let Ok(published) = events.try_recv() {
            match serde_json::from_str(published.frame.as_str()).unwrap() {
                LiveEvent::TransferUpdated(batch) => batches.push(batch),
                other => panic!("unexpected {other:?}"),
            }
        }
        batches
    }

    #[tokio::test]
    async fn writes_change_only_their_own_list_revision() {
        let (service, _app, _dir) = test_service(OFFLINE).await;
        let revision =
            |direction| service.0.list_revisions[direction_index(direction)].load(Ordering::SeqCst);
        let (download, upload) = (TransferDirection::Download, TransferDirection::Upload);

        // A persisted download change bumps only the downloads list.
        let transfer = new_transfer(download, "peer", r"album\one.flac".into(), 100, None);
        store::insert(service.database(), vec![transfer.clone()])
            .await
            .unwrap();
        let id = transfer.id.clone();
        service
            .runtime()
            .insert(transfer, CancellationToken::new(), None, true);
        service.runtime().active.get_mut(&id).unwrap().touch();
        let before = (revision(download), revision(upload));
        service.flush().await;
        assert_eq!(
            (revision(download), revision(upload)),
            (before.0 + 1, before.1)
        );

        // Removing a stored upload bumps only the uploads list, and changes its tag.
        let finished = new_transfer(upload, "peer", r"album\two.flac".into(), 100, None);
        store::insert(service.database(), vec![finished.clone()])
            .await
            .unwrap();
        let tag = service.idle_list_revision(upload, None);
        let before = (revision(download), revision(upload));
        service.cancel(upload, finished.id, true).await.unwrap();
        assert_eq!(
            (revision(download), revision(upload)),
            (before.0, before.1 + 1)
        );
        assert_ne!(service.idle_list_revision(upload, None), tag);
    }

    #[tokio::test]
    async fn flush_publishes_every_change_and_throttles_progress_writes() {
        let (service, app, dir) = test_service(OFFLINE).await;
        let filename = r"album\track.flac";
        let transfer = new_transfer(
            TransferDirection::Download,
            "peer",
            filename.into(),
            100,
            None,
        );
        let id = transfer.id.clone();
        store::insert(service.database(), vec![transfer.clone()])
            .await
            .unwrap();
        service
            .runtime()
            .insert(transfer, CancellationToken::new(), None, true);
        let stored = || async {
            store::find(service.database(), TransferDirection::Download, id.clone())
                .await
                .unwrap()
                .unwrap()
        };

        // Without subscribers nothing is published, and the pending change is dropped.
        let mut events = app.bus.receiver();
        service.flush().await;
        assert!(batches(&mut events).is_empty());

        let mut connection = app.bus.connection();
        connection.subscribe(Topic::Transfers);
        let (seq, snapshot) = service.snapshot();
        assert_eq!(seq, app.bus.seq());
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].id, id);

        // A state change is published and persisted on the next flush.
        let mut wire = soulseek::Transfer::new(
            soulseek::TransferDirection::Download,
            "peer",
            filename,
            1,
            soulseek::TransferState::IN_PROGRESS,
            100,
            0,
        );
        wire.bytes_transferred = 10;
        service.update(&id, &wire);
        service.flush().await;
        let published = batches(&mut events);
        assert_eq!(published.len(), 1);
        assert_eq!(published[0][0].state, TransferState::InProgress);
        assert_eq!(published[0][0].bytes_transferred, 10);
        assert_eq!(stored().await.state, TransferState::InProgress);
        assert_eq!(stored().await.bytes_transferred, 10);

        // Byte progress is published at once but persisted only after the interval.
        wire.bytes_transferred = 40;
        service.update(&id, &wire);
        service.update(&id, &wire);
        service.flush().await;
        let published = batches(&mut events);
        assert_eq!(published.len(), 1);
        assert_eq!(published[0][0].bytes_transferred, 40);
        assert_eq!(published[0][0].percent_complete, 40.0);
        assert_eq!(stored().await.bytes_transferred, 10);
        // Nothing changed: nothing is published.
        service.flush().await;
        assert!(batches(&mut events).is_empty());
        service.runtime().active.get_mut(&id).unwrap().persisted_at -= PROGRESS_PERSIST_INTERVAL;
        service.flush().await;
        assert_eq!(stored().await.bytes_transferred, 40);
        assert!(batches(&mut events).is_empty());

        // Shutdown persists pending progress at once.
        wire.bytes_transferred = 60;
        service.update(&id, &wire);
        service.flush_with(true).await;
        assert_eq!(stored().await.bytes_transferred, 60);
        batches(&mut events);

        // Completion is persisted and published, then the entry is dropped.
        wire.bytes_transferred = 100;
        service.update(&id, &wire);
        service.finish(&id, Ok(dir.path().join("track.flac"))).await;
        let published = batches(&mut events);
        assert_eq!(published.len(), 1);
        assert_eq!(published[0][0].state, TransferState::Succeeded);
        let stored = stored().await;
        assert_eq!(stored.state, TransferState::Succeeded);
        assert_eq!(stored.bytes_transferred, 100);
        assert!(service.runtime().active.is_empty());
        assert!(service.snapshot().1.is_empty());

        // Removals name the transfers that left the list.
        let removed = store::remove(service.database(), TransferDirection::Download, None)
            .await
            .unwrap();
        assert_eq!(removed, vec![id.clone()]);
        service.publish_removed(removed);
        let published = events.try_recv().unwrap();
        assert_eq!(
            serde_json::from_str::<LiveEvent>(published.frame.as_str()).unwrap(),
            LiveEvent::TransferRemoved { ids: vec![id] }
        );
    }
}
