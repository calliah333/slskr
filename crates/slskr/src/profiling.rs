//! Always-on, low-cost profiling for long runs.
//!
//! Counts and times the work the daemon does over hours or days, so a slow or busy
//! instance can be explained from its own numbers:
//!
//! - every database call, per database and calling line: time waiting for the
//!   connection, and time running;
//! - every API request, per method and route;
//! - how transfers end, per direction and state, and uploads held back by the
//!   [backoff](crate::transfers);
//! - process CPU time and resident memory, and Tokio's live task count.
//!
//! The numbers are exported with the Prometheus metrics (`slskr_profile_*`).

use crate::sync::Locked as _;
use std::{
    collections::HashMap,
    fmt::Write as _,
    panic::Location,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicI64, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use slskr_types::transfers::{TransferDirection, TransferState};

/// A database call that runs this long is logged when it ends.
const SLOW_DB_CALL: Duration = Duration::from_secs(1);

/// A monotonic counter.
pub struct Counter(AtomicU64);

impl Counter {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    pub fn add(&self, value: u64) {
        self.0.fetch_add(value, Relaxed);
    }

    fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
}

/// Uploads held in the queue right now because their file kept failing for the user.
pub static UPLOADS_HOLDING: Gauge = Gauge(AtomicI64::new(0));

/// A value that goes up and down.
pub struct Gauge(AtomicI64);

impl Gauge {
    pub fn add(&self, value: i64) {
        self.0.fetch_add(value, Relaxed);
    }

    fn get(&self) -> i64 {
        self.0.load(Relaxed)
    }
}

/// Uploads that waited in the queue because their file kept failing for the user.
pub static UPLOADS_HELD: Counter = Counter::new();

/// Count, total and maximum of one kind of timed work.
#[derive(Default)]
pub struct Timing {
    count: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl Timing {
    pub fn record(&self, elapsed: Duration) {
        let ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        self.count.fetch_add(1, Relaxed);
        self.total_ns.fetch_add(ns, Relaxed);
        self.max_ns.fetch_max(ns, Relaxed);
    }

    fn read(&self) -> Sample {
        Sample {
            count: self.count.load(Relaxed),
            total_ns: self.total_ns.load(Relaxed),
            max_ns: self.max_ns.load(Relaxed),
        }
    }
}

struct Sample {
    count: u64,
    total_ns: u64,
    max_ns: u64,
}

/// Timings of one database call site.
#[derive(Default)]
pub struct DbSite {
    /// From the call until the connection was free (blocking-pool queue and lock).
    pub wait: Timing,
    pub run: Timing,
}

type DbKey = (Arc<str>, &'static Location<'static>);
/// Method and matched route.
type RouteKey = (String, String);
type TransferKey = (TransferDirection, TransferState);

static DB_SITES: LazyLock<Mutex<HashMap<DbKey, Arc<DbSite>>>> = LazyLock::new(Default::default);
static HTTP_ROUTES: LazyLock<Mutex<HashMap<RouteKey, Arc<Timing>>>> =
    LazyLock::new(Default::default);
/// Ended transfers per direction (download, upload) and state.
static TRANSFER_ENDS: LazyLock<Mutex<HashMap<TransferKey, u64>>> = LazyLock::new(Default::default);

/// The timings of database calls on `database` from `site`.
pub fn db_site(database: &Arc<str>, site: &'static Location<'static>) -> Arc<DbSite> {
    DB_SITES
        .locked()
        .entry((Arc::clone(database), site))
        .or_default()
        .clone()
}

/// Logs a database call that ran for `SLOW_DB_CALL` or longer.
pub fn db_call_ended(database: &str, site: &Location<'_>, wait: Duration, run: Duration) {
    if run >= SLOW_DB_CALL {
        tracing::info!(
            database,
            site = %site_name(site),
            wait_ms = wait.as_millis() as u64,
            run_ms = run.as_millis() as u64,
            "slow database call"
        );
    }
}

/// Records how a transfer ended.
pub fn transfer_ended(direction: TransferDirection, state: TransferState) {
    *TRANSFER_ENDS
        .locked()
        .entry((direction, state))
        .or_default() += 1;
}

/// Middleware timing each request by method and matched route.
pub async fn http_timing(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".to_owned(), |path| path.as_str().to_owned());
    let method = request.method().as_str().to_owned();
    let started = Instant::now();
    let response = next.run(request).await;
    let timing = HTTP_ROUTES
        .locked()
        .entry((method, route))
        .or_default()
        .clone();
    timing.record(started.elapsed());
    response
}

/// `crates/slskr/src/transfers/store.rs:42` → `transfers/store.rs:42`.
fn site_name(site: &Location<'_>) -> String {
    let file = site.file();
    let file = file
        .rsplit_once("/src/")
        .map_or(file, |(_, relative)| relative);
    format!("{file}:{}", site.line())
}

/// CPU seconds (user + system) and resident bytes of this process, where `/proc` has them.
fn process_usage() -> Option<(f64, u64)> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the parenthesised command name; utime and stime are 14 and 15 overall.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks: u64 = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // Linux reports both in fixed units on every platform this runs on.
    const TICKS_PER_SECOND: f64 = 100.0;
    const PAGE_SIZE: u64 = 4096;
    Some((ticks as f64 / TICKS_PER_SECOND, resident_pages * PAGE_SIZE))
}

fn alive_tasks() -> Option<usize> {
    tokio::runtime::Handle::try_current()
        .ok()
        .map(|handle| handle.metrics().num_alive_tasks())
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Appends the profiling metrics in the Prometheus text format.
pub fn render(text: &mut String) {
    for (name, kind, help) in [
        (
            "db_calls",
            "counter",
            "Database calls, by database and call site",
        ),
        (
            "db_wait_seconds",
            "counter",
            "Time database calls waited for the connection",
        ),
        ("db_run_seconds", "counter", "Time database calls ran"),
        (
            "db_run_max_seconds",
            "gauge",
            "Longest run of a database call",
        ),
        (
            "http_requests",
            "counter",
            "API requests, by method and route",
        ),
        (
            "http_seconds",
            "counter",
            "Time spent answering API requests",
        ),
        ("http_max_seconds", "gauge", "Longest API request"),
        (
            "transfers_ended",
            "counter",
            "Ended transfers, by direction and state",
        ),
        (
            "uploads_held",
            "counter",
            "Uploads held back after repeated failures",
        ),
        ("uploads_holding", "gauge", "Uploads held back right now"),
        ("cpu_seconds", "counter", "CPU time of the process"),
        ("resident_bytes", "gauge", "Resident memory of the process"),
        ("tasks", "gauge", "Live Tokio tasks"),
    ] {
        let _ = writeln!(
            text,
            "# HELP slskr_profile_{name} {help}\n# TYPE slskr_profile_{name} {kind}"
        );
    }

    let mut sample = |name: &str, labels: &str, value: f64| {
        let _ = writeln!(text, "slskr_profile_{name}{labels} {value}");
    };
    let seconds = |ns: u64| ns as f64 / 1e9;
    for ((database, site), timing) in DB_SITES.locked().iter() {
        let labels = format!(
            "{{database=\"{}\",site=\"{}\"}}",
            escape(database),
            escape(&site_name(site))
        );
        let (wait, run) = (timing.wait.read(), timing.run.read());
        sample("db_calls", &labels, run.count as f64);
        sample("db_wait_seconds", &labels, seconds(wait.total_ns));
        sample("db_run_seconds", &labels, seconds(run.total_ns));
        sample("db_run_max_seconds", &labels, seconds(run.max_ns));
    }
    for ((method, route), timing) in HTTP_ROUTES.locked().iter() {
        let labels = format!("{{method=\"{method}\",route=\"{}\"}}", escape(route));
        let timing = timing.read();
        sample("http_requests", &labels, timing.count as f64);
        sample("http_seconds", &labels, seconds(timing.total_ns));
        sample("http_max_seconds", &labels, seconds(timing.max_ns));
    }
    for ((direction, state), count) in TRANSFER_ENDS.locked().iter() {
        let labels = format!(
            "{{direction=\"{}\",state=\"{}\"}}",
            direction.as_str(),
            state.as_str()
        );
        sample("transfers_ended", &labels, *count as f64);
    }
    sample("uploads_held", "", UPLOADS_HELD.get() as f64);
    sample("uploads_holding", "", UPLOADS_HOLDING.get() as f64);
    if let Some((cpu, resident)) = process_usage() {
        sample("cpu_seconds", "", cpu);
        sample("resident_bytes", "", resident as f64);
    }
    if let Some(tasks) = alive_tasks() {
        sample("tasks", "", tasks as f64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_what_was_recorded() {
        let database: Arc<str> = "profiling-test".into();
        let site = db_site(&database, Location::caller());
        site.wait.record(Duration::from_millis(2));
        site.run.record(Duration::from_millis(30));
        transfer_ended(TransferDirection::Upload, TransferState::Rejected);
        UPLOADS_HELD.add(1);
        let mut text = String::new();
        render(&mut text);
        assert!(text.contains("# TYPE slskr_profile_db_run_seconds counter\n"));
        assert!(
            text.contains(
                "slskr_profile_db_calls{database=\"profiling-test\",site=\"profiling.rs:"
            )
        );
        assert!(
            text.contains("slskr_profile_transfers_ended{direction=\"upload\",state=\"rejected\"}")
        );
    }

    #[test]
    fn site_names_are_relative_to_the_crate_source() {
        assert!(site_name(Location::caller()).starts_with("profiling.rs:"));
    }
}
