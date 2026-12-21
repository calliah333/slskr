use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use jiff::Timestamp;
use slskr_types::{
    config::{Config, GroupConfig, QueueStrategy},
    transfers::{Transfer, TransferState},
};
use tokio::{sync::oneshot, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::users::UserService;

/// Upload settings of `group`; unknown and privileged users use `groups.default`.
fn group_options<'a>(settings: &'a Config, group: &str) -> &'a GroupConfig {
    let groups = &settings.groups;
    match group {
        "default" | "privileged" => &groups.default,
        "leechers" => &groups.leechers,
        _ => groups.custom.get(group).unwrap_or(&groups.default),
    }
}

/// Looks up each user's group once per queue walk: a queue holds many files per user,
/// and dispatch may walk it once per available slot.
struct Groups<'a> {
    users: &'a UserService,
    known: HashMap<String, Arc<str>>,
}

impl<'a> Groups<'a> {
    fn new(users: &'a UserService) -> Self {
        Self {
            users,
            known: HashMap::new(),
        }
    }

    fn of(&mut self, username: &str) -> Arc<str> {
        if let Some(group) = self.known.get(username) {
            return group.clone();
        }
        let group = self.users.group(username);
        self.known.insert(username.to_owned(), group.clone());
        group
    }
}

fn fifo(group: &GroupConfig) -> bool {
    group.strategy == QueueStrategy::FirstInFirstOut
}

/// Per-user limit: the group's own when set, else the global one; 0 is unlimited.
#[derive(Default, PartialEq)]
struct Limits {
    files: Option<u32>,
    megabytes: Option<u32>,
    failures: Option<u32>,
}

fn limit(own: u32, global: u32) -> Option<u32> {
    [own, global].into_iter().find(|value| *value != 0)
}

struct Pending {
    id: String,
    username: String,
    filename: String,
    start: oneshot::Sender<()>,
    cancel: CancellationToken,
    ready: bool,
}

#[derive(Default)]
struct Waiting {
    files: usize,
    file_holds: HashSet<String>,
}

#[derive(Default)]
pub(super) struct UploadQueue {
    pending: Vec<Pending>,
    // Search replies forecast the queue frequently. Count files once on each
    // transition, but look up current group membership at forecast time.
    waiting: HashMap<String, Waiting>,
    // Group membership is pinned for the life of a slot, even on a config reload.
    running: HashMap<String, (String, Arc<str>)>,
    rotation: HashMap<String, u64>,
    turn: u64,
    /// When the earliest held user (see [`Self::dispatch`]) may start again.
    wake: Option<Instant>,
}

impl UploadQueue {
    pub(super) fn push(
        &mut self,
        transfer: &Transfer,
        cancel: CancellationToken,
    ) -> oneshot::Receiver<()> {
        let (start, receiver) = oneshot::channel();
        self.waiting
            .entry(transfer.username.clone())
            .or_default()
            .files += 1;
        self.pending.push(Pending {
            id: transfer.id.clone(),
            username: transfer.username.clone(),
            filename: transfer.filename.clone(),
            start,
            cancel,
            ready: false,
        });
        receiver
    }

    /// Makes an upload wait for [`Self::ready`] again, once the session it waited or ran in
    /// has ended. It keeps its place; one that had a slot goes to the front.
    pub(super) fn requeue(
        &mut self,
        transfer: &Transfer,
        cancel: CancellationToken,
    ) -> oneshot::Receiver<()> {
        if let Some(p) = self.pending.iter_mut().find(|p| p.id == transfer.id) {
            let (start, receiver) = oneshot::channel();
            p.start = start;
            p.ready = false;
            return receiver;
        }
        self.running.remove(&transfer.id);
        self.rotation.remove(&transfer.username);
        let receiver = self.push(transfer, cancel);
        self.pending.rotate_right(1);
        receiver
    }

    fn remove_pending(&mut self, index: usize) -> Pending {
        let pending = self.pending.remove(index);
        Self::decrement(&mut self.waiting, &pending);
        pending
    }

    fn decrement(waiting: &mut HashMap<String, Waiting>, p: &Pending) {
        let count = waiting.get_mut(&p.username).expect("queued user");
        count.file_holds.remove(&p.id);
        count.files -= 1;
        if count.files == 0 {
            waiting.remove(&p.username);
        }
    }

    pub(super) fn file_hold(&mut self, t: &Transfer, held: bool) {
        if let Some(waiting) = self.waiting.get_mut(&t.username) {
            if held {
                waiting.file_holds.insert(t.id.clone());
            } else {
                waiting.file_holds.remove(&t.id);
            }
        }
    }

    /// Remove a cancelled batch in one pass, before peers ask for positions.
    /// Running transfers keep their slots until the wire tasks finish.
    pub(super) fn prune_cancelled(&mut self) {
        for p in self.pending.extract_if(.., |p| p.cancel.is_cancelled()) {
            Self::decrement(&mut self.waiting, &p);
            if !self.waiting.contains_key(&p.username)
                && !self.running.values().any(|(name, _)| *name == p.username)
            {
                self.rotation.remove(&p.username);
            }
        }
    }

    pub(super) fn ready(&mut self, id: &str) {
        if let Some(p) = self.pending.iter_mut().find(|p| p.id == id) {
            p.ready = true;
        }
    }

    pub(super) fn release(&mut self, id: &str) {
        let user = if let Some((user, _)) = self.running.remove(id) {
            user
        } else if let Some(index) = self.pending.iter().position(|p| p.id == id) {
            self.remove_pending(index).username
        } else {
            return;
        };
        if !self.waiting.contains_key(&user)
            && !self.running.values().any(|(name, _)| *name == user)
        {
            self.rotation.remove(&user);
        }
    }

    fn turn_of(&self, username: &str) -> u64 {
        self.rotation.get(username).copied().unwrap_or(0)
    }

    /// Starts pending uploads while slots are free. Users for whom `held` returns a delay
    /// (see [`super::backoff`]) are skipped; [`Self::wake_due`] says when to try again.
    pub(super) fn dispatch(
        &mut self,
        users: &UserService,
        cfg: &Config,
        slots: u32,
        held: impl Fn(&str) -> Option<Duration>,
    ) {
        let slots = slots as usize;
        let mut groups = Groups::new(users);
        let mut wake = None::<Instant>;
        let mut skip = HashSet::<String>::new();
        for username in self.waiting.keys() {
            if let Some(delay) = held(username) {
                let at = Instant::now() + delay;
                wake = Some(wake.map_or(at, |wake| wake.min(at)));
                skip.insert(username.clone());
            }
        }
        self.wake = wake;
        while self.running.len() < slots {
            let mut running_groups = HashMap::<&str, usize>::new();
            let mut running_users = HashSet::with_capacity(self.running.len());
            for (user, group) in self.running.values() {
                *running_groups.entry(group).or_default() += 1;
                running_users.insert(user.as_str());
            }
            // Each group nominates one eligible file using its own strategy.
            // Break equal priorities by queue order, never by group name.
            let candidates = self.pending.iter().enumerate().filter_map(|(i, p)| {
                if !p.ready
                    || running_users.contains(p.username.as_str())
                    || skip.contains(&p.username)
                    || p.start.is_closed()
                    || p.cancel.is_cancelled()
                {
                    return None;
                }
                let group = groups.of(&p.username);
                let options = group_options(cfg, &group);
                let (priority, group_slots, fifo) = match &*group {
                    "blacklisted" => return None,
                    "privileged" => (0, slots, true),
                    _ => (
                        options.priority.max(1),
                        match options.slots {
                            0 => slots,
                            group_slots => group_slots as usize,
                        },
                        fifo(options),
                    ),
                };
                if running_groups.get(&*group).copied().unwrap_or(0) >= group_slots {
                    return None;
                }
                let turn = if fifo { 0 } else { self.turn_of(&p.username) };
                Some((group, (priority, turn, i)))
            });
            let mut nominees = HashMap::new();
            for (group, candidate) in candidates {
                let best = nominees.entry(group).or_insert(candidate);
                *best = (*best).min(candidate);
            }
            let Some((group, (_, _, i))) = nominees
                .into_iter()
                .min_by_key(|(_, (priority, _, index))| (*priority, *index))
            else {
                break;
            };
            let p = self.remove_pending(i);
            if p.start.send(()).is_ok() {
                self.turn += 1;
                self.rotation.insert(p.username.clone(), self.turn);
                self.running.insert(p.id, (p.username, group));
            } else if !self.waiting.contains_key(&p.username) {
                self.rotation.remove(&p.username);
            }
        }
    }

    fn file_held(&self, p: &Pending) -> bool {
        self.waiting
            .get(&p.username)
            .is_some_and(|waiting| waiting.file_holds.contains(&p.id))
    }

    /// Whether a held user's delay has passed, so [`Self::dispatch`] should run again.
    pub(super) fn wake_due(&self) -> bool {
        self.wake.is_some_and(|wake| wake <= Instant::now())
    }

    /// The users with waiting files.
    pub(super) fn users(&self) -> impl Iterator<Item = &str> {
        self.waiting.keys().map(String::as_str)
    }

    #[cfg(test)]
    pub(super) fn ready_files(&self) -> usize {
        self.pending.iter().filter(|p| p.ready).count()
    }

    pub(super) fn slots_used(&self) -> u32 {
        // Dispatch never admits more than a u32 slot limit.
        self.running.len() as u32
    }

    pub(super) fn group(&self, id: &str) -> Option<&str> {
        self.running.get(id).map(|(_, group)| &**group)
    }

    pub(super) fn position(
        &self,
        users: &UserService,
        cfg: &Config,
        username: &str,
        filename: &str,
        held: impl Fn(&str) -> bool,
    ) -> Option<u32> {
        let target = self
            .pending
            .iter()
            .position(|p| p.username == username && p.filename == filename)?;
        let mut groups = Groups::new(users);
        let group = groups.of(username);
        let settings = group_options(cfg, &group);
        // A paused file keeps its nominal place. For a ready file, omit
        // requests the scheduler would skip until their holds expire.
        let paused = held(username) || self.file_held(&self.pending[target]);
        let eligible = |p: &Pending| paused || !self.file_held(p);
        let position = if &*group == "privileged" || fifo(settings) {
            // Look each user up once.
            let mut counted = HashMap::<&str, bool>::new();
            self.pending[..target]
                .iter()
                .filter(|p| {
                    *counted.entry(&p.username).or_insert_with(|| {
                        groups.of(&p.username) == group && (paused || !held(&p.username))
                    }) && eligible(p)
                })
                .count()
        } else {
            // In each round, users go in order of last turn, breaking ties
            // by first request. Count full rounds plus those ahead in this one.
            let own = |p: &&Pending| p.username == username && eligible(p);
            let round = self.pending[..target].iter().filter(own).count();
            let turn = self.turn_of(username);
            let mut requested_before = None::<HashSet<&str>>;
            self.waiting
                .iter()
                .filter(|(user, _)| groups.of(user) == group)
                .map(|(user, waiting)| {
                    let files = if paused {
                        waiting.files
                    } else if held(user) {
                        0
                    } else {
                        waiting.files - waiting.file_holds.len()
                    };
                    if files <= round {
                        return files;
                    }
                    let ahead = match self.turn_of(user).cmp(&turn) {
                        Ordering::Less => true,
                        Ordering::Greater => false,
                        Ordering::Equal => requested_before
                            .get_or_insert_with(|| {
                                self.pending
                                    .iter()
                                    .take_while(|p| !own(p))
                                    .filter(|p| eligible(p))
                                    .map(|p| p.username.as_str())
                                    .collect()
                            })
                            .contains(user.as_str()),
                    };
                    round + usize::from(ahead)
                })
                .sum::<usize>()
        };
        Some(position.min(u32::MAX as usize) as u32)
    }

    pub(super) fn forecast(
        &self,
        users: &UserService,
        cfg: &Config,
        global: u32,
        username: &str,
        held: impl Fn(&str) -> bool,
    ) -> (u32, u32, bool) {
        let group = users.group(username);
        if &*group == "blacklisted" {
            return (0, 0, false);
        }
        let global = global as usize;
        let settings = group_options(cfg, &group);
        let slots = if &*group == "privileged" {
            global
        } else {
            match settings.slots {
                0 => global,
                group_slots => global.min(group_slots as usize),
            }
        };
        let used = self
            .running
            .values()
            .filter(|(_, name)| *name == group)
            .count();
        let paused = held(username);
        let free = !paused
            && self.running.len() < global
            && used < slots
            && !self.running.values().any(|(user, _)| user == username);
        if free {
            return (slots as u32, 0, true);
        }
        let by_file = &*group == "privileged" || fifo(settings);
        let position: usize = self
            .waiting
            .iter()
            .filter(|(user, _)| user.as_str() == username || users.group(user) == group)
            .map(|(user, count)| {
                let files = if paused {
                    count.files
                } else if held(user) {
                    0
                } else {
                    count.files - count.file_holds.len()
                };
                if by_file { files } else { files.min(1) }
            })
            .sum();
        (slots as u32, position.min(u32::MAX as usize) as u32, false)
    }
}

struct Completion {
    started: Timestamp,
    size: u64,
    success: bool,
}

#[derive(Default)]
pub(super) struct UploadHistory(HashMap<String, Vec<Completion>>);

impl UploadHistory {
    pub(super) fn record(&mut self, transfer: &Transfer) {
        if let Some(started_at) = transfer.started_at {
            self.record_start(super::store::Started {
                username: transfer.username.clone(),
                started_at,
                size: transfer.size,
                succeeded: transfer.state == TransferState::Succeeded,
            });
        }
    }

    /// Records an upload read back from the store at startup.
    pub(super) fn record_start(&mut self, started: super::store::Started) {
        if started.started_at >= Timestamp::now() - jiff::SignedDuration::from_hours(24 * 7) {
            self.0
                .entry(started.username)
                .or_default()
                .push(Completion {
                    started: started.started_at,
                    size: started.size,
                    success: started.succeeded,
                });
        }
    }

    pub(super) fn prune(&mut self) {
        let cutoff = Timestamp::now() - jiff::SignedDuration::from_hours(24 * 7);
        self.0.retain(|_, entries| {
            entries.retain(|entry| entry.started >= cutoff);
            !entries.is_empty()
        });
    }

    pub(super) fn check<'a>(
        &self,
        user_uploads: impl Iterator<Item = &'a Transfer>,
        cfg: &Config,
        group: &str,
        username: &str,
        size: u64,
    ) -> Result<(), String> {
        if group == "privileged" {
            return Ok(());
        }
        let own = &group_options(cfg, group).limits;
        let global = &cfg.uploads.limits;
        let queued = Limits {
            files: limit(own.queued_files, global.queued_files),
            megabytes: limit(own.queued_megabytes, global.queued_megabytes),
            failures: None,
        };
        if queued.files.is_some() || queued.megabytes.is_some() {
            let mut files = 0;
            let mut bytes = 0_u64;
            for t in user_uploads {
                files += 1;
                bytes = bytes.saturating_add(t.size);
            }
            let (files, bytes) = exceeds(&queued, files, bytes, size);
            if bytes {
                return Err("Too many megabytes".into());
            }
            if files {
                return Err("Too many files".into());
            }
        }
        let now = Timestamp::now();
        for (days, period, limit) in [
            (
                7,
                "this week",
                Limits {
                    files: limit(own.weekly_files, global.weekly_files),
                    megabytes: limit(own.weekly_megabytes, global.weekly_megabytes),
                    failures: limit(own.weekly_failures, global.weekly_failures),
                },
            ),
            (
                1,
                "today",
                Limits {
                    files: limit(own.daily_files, global.daily_files),
                    megabytes: limit(own.daily_megabytes, global.daily_megabytes),
                    failures: limit(own.daily_failures, global.daily_failures),
                },
            ),
        ] {
            if limit == Limits::default() {
                continue;
            }
            let cutoff = now - jiff::SignedDuration::from_hours(24 * days);
            let mut failures = 0;
            let mut files = 0;
            let mut bytes = 0_u64;
            for t in self
                .0
                .get(username)
                .into_iter()
                .flatten()
                .filter(|t| t.started >= cutoff)
            {
                if t.success {
                    files += 1;
                    bytes = bytes.saturating_add(t.size);
                } else {
                    failures += 1;
                }
            }
            if limit.failures.is_some_and(|max| failures >= i64::from(max)) {
                return Err(format!("Too many failed transfers {period}"));
            }
            let (files, bytes) = exceeds(&limit, files, bytes, size);
            if files || bytes {
                return Err(format!(
                    "Too many {} {period}",
                    if files { "files" } else { "megabytes" }
                ));
            }
        }
        Ok(())
    }
}

fn exceeds(limit: &Limits, files: i64, bytes: u64, size: u64) -> (bool, bool) {
    (
        limit.files.is_some_and(|max| files + 1 > i64::from(max)),
        limit
            .megabytes
            .is_some_and(|max| bytes.saturating_add(size) > u64::from(max) * 1_000_000),
    )
}

#[derive(Default)]
pub(super) struct Bandwidth {
    groups: HashMap<String, Schedule>,
}

struct Schedule {
    rate: u64,
    next: Instant,
    changed: CancellationToken,
}

impl Drop for Schedule {
    fn drop(&mut self) {
        self.changed.cancel();
    }
}

impl Bandwidth {
    pub(super) fn reload(&mut self, cfg: &Config) {
        self.groups.retain(|group, schedule| {
            rate(group_options(cfg, group).speed_limit) == Some(schedule.rate)
        });
    }

    // The client owns the global limit. This timeline serializes reservations
    // for transfers that share the same group limit.
    pub(super) fn grant(
        &mut self,
        cfg: &Config,
        group: Option<&str>,
        bytes: usize,
    ) -> (usize, Option<(Instant, CancellationToken)>) {
        let now = Instant::now();
        let Some(group) = group.filter(|group| *group != "privileged") else {
            return (bytes, None);
        };
        let Some(rate) = rate(group_options(cfg, group).speed_limit) else {
            self.groups.remove(group);
            return (bytes, None);
        };
        let bytes = bytes.min((rate as usize / 10).max(1));
        let duration = Duration::from_secs_f64(bytes as f64 / rate as f64);
        // A sender can see new settings before the reload loop does.
        if self.groups.get(group).is_none_or(|s| s.rate != rate) {
            self.groups.insert(
                group.into(),
                Schedule {
                    rate,
                    next: now,
                    changed: CancellationToken::new(),
                },
            );
        }
        let schedule = self.groups.get_mut(group).expect("group schedule");
        schedule.next = now.max(schedule.next) + duration;
        (bytes, Some((schedule.next, schedule.changed.clone())))
    }
}

pub(super) fn has_group_speed_limit(cfg: &Config) -> bool {
    let groups = &cfg.groups;
    std::iter::once(&groups.default)
        .chain([&groups.leechers])
        .chain(groups.custom.values())
        .any(|group| rate(group.speed_limit).is_some())
}

fn rate(kib: u32) -> Option<u64> {
    (kib > 0).then(|| u64::from(kib) * 1024)
}

#[cfg(test)]
mod tests {
    use slskr_types::transfers::TransferDirection;

    use super::*;
    use crate::transfers::{
        new_transfer,
        tests::{OFFLINE, test_service},
    };

    #[test]
    fn applies_group_and_global_quotas_except_to_privileged_users() {
        let mut cfg = Config::default();
        cfg.uploads.limits.daily_files = 1;
        cfg.groups.default.limits.queued_megabytes = 1;
        let mut upload = new_transfer(
            TransferDirection::Upload,
            "peer",
            "first".into(),
            500_000,
            None,
        );
        let mut history = UploadHistory::default();
        assert_eq!(
            history.check([&upload].into_iter(), &cfg, "default", "peer", 500_001),
            Err("Too many megabytes".into())
        );
        upload.started_at = Some(Timestamp::now());
        upload.state = TransferState::Succeeded;
        history.record(&upload);
        assert_eq!(
            history.check(std::iter::empty(), &cfg, "default", "peer", 1),
            Err("Too many files today".into())
        );
        assert!(
            history
                .check(std::iter::empty(), &cfg, "privileged", "peer", 1)
                .is_ok()
        );
    }

    #[test]
    fn serializes_group_bandwidth_reservations() {
        let mut cfg = Config::default();
        cfg.groups.default.speed_limit = 10;
        let mut bandwidth = Bandwidth::default();
        let (first, ready) = bandwidth.grant(&cfg, Some("default"), 8_192);
        assert_eq!(first, 1_024);
        let (second, next) = bandwidth.grant(&cfg, Some("default"), 8_192);
        assert_eq!(second, 1_024);
        let (ready, changed) = ready.unwrap();
        assert!(next.unwrap().0 >= ready + Duration::from_millis(100));
        bandwidth.reload(&cfg);
        assert!(!changed.is_cancelled());
        cfg.groups.default.speed_limit = 20;
        bandwidth.reload(&cfg);
        assert!(changed.is_cancelled());
        assert_eq!(bandwidth.grant(&cfg, Some("privileged"), 8_192).0, 8_192);
    }

    #[test]
    fn only_changed_groups_retry_pending_bandwidth_requests() {
        let mut cfg = Config::default();
        cfg.groups.default.speed_limit = 20;
        cfg.groups.leechers.speed_limit = 5;
        let mut bandwidth = Bandwidth::default();
        let (_, other) = bandwidth.grant(&cfg, Some("leechers"), 8192);
        let (_, pending) = bandwidth.grant(&cfg, Some("default"), 8192);
        cfg.groups.default.speed_limit = 10;
        // A new request can arrive before the options watcher runs.
        let (bytes, replacement) = bandwidth.grant(&cfg, Some("default"), 8192);
        assert_eq!(bytes, 1024);
        assert!(pending.unwrap().1.is_cancelled());
        let (_, changed) = replacement.unwrap();
        bandwidth.reload(&cfg);
        assert!(!changed.is_cancelled());
        cfg.groups.default.speed_limit = 0;
        bandwidth.reload(&cfg);
        assert!(changed.is_cancelled());
        assert!(!other.unwrap().1.is_cancelled());
        assert_eq!(bandwidth.grant(&cfg, Some("default"), 8192).0, 8192);
    }

    #[tokio::test]
    async fn cancelling_a_batch_updates_peer_estimates_but_keeps_running_slots() {
        let (_, app, _dir) = test_service(OFFLINE).await;
        let users = &app.services.users;
        let mut cfg = Config::default();
        let mut queue = UploadQueue::default();
        let cancel = CancellationToken::new();
        let mut receivers = Vec::new();
        for (user, name) in [("a", "sending"), ("a", "one"), ("b", "two"), ("c", "next")] {
            let t = new_transfer(TransferDirection::Upload, user, name.into(), 1, None);
            let token = if user == "c" {
                CancellationToken::new()
            } else {
                cancel.clone()
            };
            receivers.push(queue.push(&t, token));
            queue.ready(&t.id);
        }
        queue.dispatch(users, &cfg, 1, |_| None);
        receivers[0].try_recv().unwrap();
        cancel.cancel();
        queue.prune_cancelled();
        assert_eq!(queue.slots_used(), 1);
        assert_eq!(queue.position(users, &cfg, "a", "one", |_| false), None);
        for strategy in [QueueStrategy::RoundRobin, QueueStrategy::FirstInFirstOut] {
            cfg.groups.default.strategy = strategy;
            assert_eq!(queue.position(users, &cfg, "c", "next", |_| false), Some(0));
            assert_eq!(
                queue.forecast(users, &cfg, 1, "other", |_| false),
                (1, 1, false)
            );
        }
    }

    #[tokio::test]
    async fn cancelled_upload_skips_its_turn_before_the_receiver_closes() {
        let (_, app, _dir) = test_service(OFFLINE).await;
        let mut queue = UploadQueue::default();
        let file = |user| new_transfer(TransferDirection::Upload, user, "f".into(), 1, None);
        let first = file("first");
        let next = file("next");
        let cancel = CancellationToken::new();
        let mut cancelled = queue.push(&first, cancel.clone());
        let mut waiting = queue.push(&next, CancellationToken::new());
        queue.ready(&first.id);
        queue.ready(&next.id);

        // The wire task hasn't observed cancellation yet and still owns its receiver.
        cancel.cancel();
        queue.dispatch(&app.services.users, &Config::default(), 1, |_| None);
        waiting.try_recv().unwrap();
        assert!(cancelled.try_recv().is_err());
        queue.release(&first.id);
        assert_eq!(queue.slots_used(), 1);
        queue.release(&next.id);
        assert_eq!(queue.slots_used(), 0);
    }

    #[tokio::test]
    async fn forecasts_skip_user_and_file_holds_for_ready_peers() {
        let (_, app, _dir) = test_service(OFFLINE).await;
        let users = &app.services.users;
        let mut cfg = Config::default();
        let mut queue = UploadQueue::default();
        let mut entries = Vec::new();
        for (user, name) in [("a", "one"), ("a", "two"), ("a", "three"), ("b", "four")] {
            let t = new_transfer(TransferDirection::Upload, user, name.into(), 1, None);
            let slot = queue.push(&t, CancellationToken::new());
            entries.push((t, slot));
        }
        let held = |user: &str| user == "b";
        queue.file_hold(&entries[0].0, true);
        assert_eq!(queue.forecast(users, &cfg, 0, "other", held).1, 1);
        cfg.groups.default.strategy = QueueStrategy::FirstInFirstOut;
        assert_eq!(queue.forecast(users, &cfg, 0, "other", held).1, 2);
        assert_eq!(queue.forecast(users, &cfg, 1, "b", held), (1, 4, false));
        queue.release(&entries[0].0.id);
        assert_eq!(queue.forecast(users, &cfg, 0, "other", held).1, 2);
        queue.file_hold(&entries[1].0, true);
        queue.file_hold(&entries[2].0, true);
        assert_eq!(queue.forecast(users, &cfg, 0, "other", held).1, 0);
        queue.file_hold(&entries[1].0, false);
        assert_eq!(queue.forecast(users, &cfg, 0, "other", held).1, 1);
    }

    #[tokio::test]
    async fn forecasts_track_queued_users_and_files_through_dispatch_and_release() {
        let (_, app, _dir) = test_service(OFFLINE).await;
        let users = &app.services.users;
        let mut cfg = Config::default();
        let mut queue = UploadQueue::default();
        let mut entries = Vec::new();
        for (user, name) in [("a", "one"), ("a", "two"), ("b", "three"), ("b", "four")] {
            let t = new_transfer(TransferDirection::Upload, user, name.into(), 1, None);
            entries.push((t.id.clone(), queue.push(&t, CancellationToken::new())));
            queue.ready(&t.id);
        }
        assert_eq!(queue.forecast(users, &cfg, 0, "a", |_| false).1, 2);
        assert_eq!(
            queue.forecast(users, &cfg, 1, "a", |user| user == "a"),
            (1, 2, false)
        );
        assert_eq!(queue.forecast(users, &cfg, 1, "a", |_| false), (1, 0, true));
        assert_eq!(queue.position(users, &cfg, "a", "one", |_| false), Some(0));
        assert_eq!(
            queue.position(users, &cfg, "b", "three", |_| false),
            Some(1)
        );
        assert_eq!(queue.position(users, &cfg, "a", "two", |_| false), Some(2));
        cfg.groups.default.strategy = QueueStrategy::FirstInFirstOut;
        assert_eq!(queue.forecast(users, &cfg, 0, "other", |_| false).1, 4);
        assert_eq!(queue.position(users, &cfg, "a", "two", |_| false), Some(1));
        queue.dispatch(users, &cfg, 1, |_| None);
        assert_eq!(queue.slots_used(), 1);
        assert!(entries[0].1.try_recv().is_ok());
        assert_eq!(queue.forecast(users, &cfg, 1, "other", |_| false).1, 3);
        cfg.groups.default.strategy = QueueStrategy::RoundRobin;
        assert_eq!(
            queue.position(users, &cfg, "b", "three", |_| false),
            Some(0)
        );
        assert_eq!(queue.position(users, &cfg, "a", "two", |_| false), Some(1));
        assert_eq!(queue.position(users, &cfg, "b", "four", |_| false), Some(2));
        queue.release(&entries[1].0);
        assert_eq!(queue.slots_used(), 1);
        queue.release(&entries[0].0);
        assert_eq!(queue.slots_used(), 0);
        assert_eq!(queue.forecast(users, &cfg, 0, "other", |_| false).1, 1);
        queue.dispatch(users, &cfg, 1, |_| None);
        assert!(entries[2].1.try_recv().is_ok());
        queue.release(&entries[2].0);
        queue.release(&entries[3].0);
        assert_eq!(queue.forecast(users, &cfg, 0, "other", |_| false).1, 0);
    }

    #[tokio::test]
    async fn equal_priorities_use_queue_order_after_each_group_picks_its_candidate() {
        let config = format!(
            "{OFFLINE}[groups.zebra]\nmembers = ['first', 'second']\n[groups.alpha]\nmembers = ['third']\nstrategy = 'firstinfirstout'\n"
        );
        let (_, app, _dir) = test_service(&config).await;
        let cfg = app.core.options.get();
        let mut queue = UploadQueue::default();
        let mut entries = Vec::new();
        for (i, user) in ["first", "first", "third", "second", "third"]
            .into_iter()
            .enumerate()
        {
            let t = new_transfer(TransferDirection::Upload, user, i.to_string(), 1, None);
            entries.push((t.id.clone(), queue.push(&t, CancellationToken::new())));
            queue.ready(&t.id);
        }
        // First wins over alphabetically earlier alpha. Zebra then nominates
        // second before first's next file, leaving third's older request ahead.
        for i in [0, 2, 3, 1, 4] {
            queue.dispatch(&app.services.users, &cfg, 1, |_| None);
            assert!(entries[i].1.try_recv().is_ok(), "expected file {i}");
            queue.release(&entries[i].0);
        }
    }

    #[tokio::test]
    async fn positions_skip_paused_files_without_losing_their_place() {
        let (_, app, _dir) = test_service(OFFLINE).await;
        let users = &app.services.users;
        let mut cfg = Config::default();
        let mut queue = UploadQueue::default();
        let mut entries = Vec::new();
        for (user, name) in [("a", "one"), ("b", "two"), ("a", "three"), ("b", "four")] {
            let t = new_transfer(TransferDirection::Upload, user, name.into(), 1, None);
            let slot = queue.push(&t, CancellationToken::new());
            entries.push((t, slot));
        }
        for (strategy, held, expected) in [
            (QueueStrategy::RoundRobin, true, [1, 0, 1]),
            (QueueStrategy::RoundRobin, false, [1, 2, 3]),
            (QueueStrategy::FirstInFirstOut, true, [1, 0, 1]),
            (QueueStrategy::FirstInFirstOut, false, [1, 2, 3]),
        ] {
            cfg.groups.default.strategy = strategy;
            queue.file_hold(&entries[0].0, held);
            queue.file_hold(&entries[1].0, held);
            let positions = [("b", "two"), ("a", "three"), ("b", "four")]
                .map(|(user, name)| queue.position(users, &cfg, user, name, |_| false).unwrap());
            assert_eq!(positions, expected);
        }
    }

    #[tokio::test]
    async fn held_users_wait_while_others_start() {
        let (_, app, _dir) = test_service(OFFLINE).await;
        let cfg = Config::default();
        let mut queue = UploadQueue::default();
        let mut started = Vec::new();
        for user in ["held", "free"] {
            let t = new_transfer(TransferDirection::Upload, user, "f".into(), 1, None);
            started.push(queue.push(&t, CancellationToken::new()));
            queue.ready(&t.id);
        }
        let hold = |user: &str| (user == "held").then_some(Duration::from_millis(50));
        queue.dispatch(&app.services.users, &cfg, 2, hold);
        assert_eq!(queue.slots_used(), 1);
        assert!(started[1].try_recv().is_ok());
        assert!(started[0].try_recv().is_err());
        assert!(!queue.wake_due());
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(queue.wake_due());
        queue.dispatch(&app.services.users, &cfg, 2, |_| None);
        assert!(started[0].try_recv().is_ok());
        assert!(!queue.wake_due());
    }

    /// A peer is told the place in which the scheduler then starts the file.
    #[tokio::test]
    async fn positions_are_the_order_uploads_start_in() {
        use rand::{Rng, SeedableRng};
        let (_, app, _dir) = test_service(OFFLINE).await;
        let users = &app.services.users;
        let mut cfg = Config::default();
        let held = |user: &str| user == "user 0";
        let rng = &mut rand::rngs::StdRng::seed_from_u64(1);
        for round in 0..200 {
            cfg.groups.default.strategy = if round % 2 == 0 {
                QueueStrategy::RoundRobin
            } else {
                QueueStrategy::FirstInFirstOut
            };
            let mut queue = UploadQueue::default();
            let mut files = Vec::new();
            let peers = rng.random_range(1..8);
            for i in 0..30 {
                let user = format!("user {}", rng.random_range(0..peers));
                let t = new_transfer(TransferDirection::Upload, &user, i.to_string(), 1, None);
                let slot = queue.push(&t, CancellationToken::new());
                if rng.random_range(0..4) == 0 {
                    queue.file_hold(&t, true);
                } else {
                    queue.ready(&t.id);
                }
                files.push((t, slot));
            }
            let start = |queue: &mut UploadQueue| {
                queue.dispatch(users, &cfg, 1, |user| {
                    held(user).then_some(Duration::from_secs(60))
                });
                let id = queue.running.keys().next().cloned()?;
                queue.release(&id);
                Some(id)
            };
            // Users have had different numbers of turns.
            for _ in 0..rng.random_range(0..10) {
                start(&mut queue);
            }
            let positions = files
                .iter()
                .filter_map(|(t, _)| {
                    let position = queue.position(users, &cfg, &t.username, &t.filename, held)?;
                    Some((t.id.clone(), position))
                })
                .collect::<HashMap<_, _>>();
            for place in 0.. {
                let Some(id) = start(&mut queue) else { break };
                assert_eq!(positions[&id], place);
            }
        }
    }

    #[tokio::test]
    async fn requeued_uploads_keep_their_place_and_wait_to_be_ready() {
        let (_, app, _dir) = test_service(OFFLINE).await;
        let users = &app.services.users;
        let cfg = Config::default();
        let mut queue = UploadQueue::default();
        let mut entries = ["a", "b", "c"].map(|user| {
            let t = new_transfer(TransferDirection::Upload, user, "file".into(), 1, None);
            let slot = queue.push(&t, CancellationToken::new());
            queue.ready(&t.id);
            (t, slot)
        });
        queue.dispatch(users, &cfg, 1, |_| None);
        entries[0].1.try_recv().unwrap();
        for i in [2, 0, 1] {
            entries[i].1 = queue.requeue(&entries[i].0, CancellationToken::new());
        }
        queue.dispatch(users, &cfg, 3, |_| None);
        assert_eq!(queue.slots_used(), 0);
        for (t, slot) in &mut entries {
            queue.ready(&t.id);
            assert!(slot.try_recv().is_err());
        }
        for (t, slot) in &mut entries {
            queue.dispatch(users, &cfg, 1, |_| None);
            slot.try_recv().unwrap();
            queue.release(&t.id);
        }
        assert!(queue.waiting.is_empty() && queue.rotation.is_empty());
    }
}
