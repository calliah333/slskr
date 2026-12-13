use std::{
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
    ready: bool,
}

#[derive(Default)]
pub(super) struct UploadQueue {
    pending: Vec<Pending>,
    // Search replies forecast the queue frequently. Count files once on each
    // transition, but look up current group membership at forecast time.
    waiting: HashMap<String, usize>,
    // Group membership is pinned for the life of a slot, even on a config reload.
    running: HashMap<String, (String, Arc<str>)>,
    rotation: HashMap<String, u64>,
    turn: u64,
    /// When the earliest held user (see [`Self::dispatch`]) may start again.
    wake: Option<Instant>,
}

impl UploadQueue {
    pub(super) fn push(&mut self, transfer: &Transfer) -> oneshot::Receiver<()> {
        let (start, receiver) = oneshot::channel();
        *self.waiting.entry(transfer.username.clone()).or_default() += 1;
        self.pending.push(Pending {
            id: transfer.id.clone(),
            username: transfer.username.clone(),
            filename: transfer.filename.clone(),
            start,
            ready: false,
        });
        receiver
    }

    fn remove_pending(&mut self, index: usize) -> Pending {
        let pending = self.pending.remove(index);
        let count = self
            .waiting
            .get_mut(&pending.username)
            .expect("queued user");
        *count -= 1;
        if *count == 0 {
            self.waiting.remove(&pending.username);
        }
        pending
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
                let turn = if fifo {
                    0
                } else {
                    self.rotation.get(&p.username).copied().unwrap_or(0)
                };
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

    /// Whether a held user's delay has passed, so [`Self::dispatch`] should run again.
    pub(super) fn wake_due(&self) -> bool {
        self.wake.is_some_and(|wake| wake <= Instant::now())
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
    ) -> Option<u32> {
        let target = self
            .pending
            .iter()
            .position(|p| p.username == username && p.filename == filename)?;
        let mut groups = Groups::new(users);
        let group = groups.of(username);
        let settings = group_options(cfg, &group);
        let position = if &*group == "privileged" || fifo(settings) {
            self.pending[..target]
                .iter()
                .filter(|p| groups.of(&p.username) == group)
                .count()
        } else {
            let own = self.pending[..target]
                .iter()
                .filter(|p| p.username == username)
                .count();
            own + self
                .waiting
                .iter()
                .filter(|(user, _)| user.as_str() != username && users.group(user) == group)
                .map(|(_, count)| (*count).min(own + 1))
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
        let free = self.running.len() < global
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
            .map(|(_, count)| if by_file { *count } else { 1 })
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
        active: impl Iterator<Item = &'a Transfer>,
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
            for t in active.filter(|t| t.username == username) {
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
    groups: HashMap<String, Instant>,
}

impl Bandwidth {
    // The client owns the global limit. This timeline serializes reservations
    // for transfers that share the same group limit.
    pub(super) fn grant(
        &mut self,
        cfg: &Config,
        group: Option<&str>,
        bytes: usize,
    ) -> (usize, Instant) {
        let now = Instant::now();
        let Some(group) = group.filter(|group| *group != "privileged") else {
            return (bytes, now);
        };
        let Some(rate) = rate(group_options(cfg, group).speed_limit) else {
            self.groups.remove(group);
            return (bytes, now);
        };
        let bytes = bytes.min((rate as usize / 10).max(1));
        let duration = Duration::from_secs_f64(bytes as f64 / rate as f64);
        let ready = if let Some(next) = self.groups.get_mut(group) {
            *next = now.max(*next) + duration;
            *next
        } else {
            let next = now + duration;
            self.groups.insert(group.into(), next);
            next
        };
        (bytes, ready)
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
        assert!(next >= ready + Duration::from_millis(100));
        assert_eq!(bandwidth.grant(&cfg, Some("privileged"), 8_192).0, 8_192);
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
            entries.push((t.id.clone(), queue.push(&t)));
            queue.ready(&t.id);
        }
        assert_eq!(queue.forecast(users, &cfg, 0, "a").1, 2);
        assert_eq!(queue.position(users, &cfg, "a", "two"), Some(3));
        cfg.groups.default.strategy = QueueStrategy::FirstInFirstOut;
        assert_eq!(queue.forecast(users, &cfg, 0, "other").1, 4);
        assert_eq!(queue.position(users, &cfg, "a", "two"), Some(1));
        queue.dispatch(users, &cfg, 1, |_| None);
        assert_eq!(queue.slots_used(), 1);
        assert!(entries[0].1.try_recv().is_ok());
        assert_eq!(queue.forecast(users, &cfg, 1, "other").1, 3);
        queue.release(&entries[1].0);
        assert_eq!(queue.slots_used(), 1);
        queue.release(&entries[0].0);
        assert_eq!(queue.slots_used(), 0);
        cfg.groups.default.strategy = QueueStrategy::RoundRobin;
        assert_eq!(queue.forecast(users, &cfg, 0, "other").1, 1);
        queue.release(&entries[2].0);
        queue.release(&entries[3].0);
        assert_eq!(queue.forecast(users, &cfg, 0, "other").1, 0);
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
            entries.push((t.id.clone(), queue.push(&t)));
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
    async fn held_users_wait_while_others_start() {
        let (_, app, _dir) = test_service(OFFLINE).await;
        let cfg = Config::default();
        let mut queue = UploadQueue::default();
        let mut started = Vec::new();
        for user in ["held", "free"] {
            let t = new_transfer(TransferDirection::Upload, user, "f".into(), 1, None);
            started.push(queue.push(&t));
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
}
