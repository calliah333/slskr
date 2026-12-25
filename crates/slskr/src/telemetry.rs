//! Live transfer telemetry and report endpoints.

pub mod reports;

use std::{
    collections::VecDeque,
    fmt::Write as _,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    app::{AppState, Core},
    auth::{Authenticated, constant_time_eq},
    http::{Json, Routes},
    sync::Locked,
    transfers::TransferService,
};
use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jiff::Timestamp;
use slskr_types::{
    config::MetricsConfig,
    realtime::{Event, Topic},
    telemetry::{CurrentMetrics, DirectionMetrics, SPEED_WINDOW, SpeedHistory, SpeedSample},
};

#[derive(Clone)]
pub struct TelemetryService {
    pub reports: reports::ReportsService,
    transfers: TransferService,
    bus: crate::realtime::EventBus,
    scrape_token: Option<String>,
    speeds: Arc<Mutex<VecDeque<SpeedSample>>>,
}

impl TelemetryService {
    pub fn new(core: &Core, transfers: &TransferService) -> anyhow::Result<Self> {
        let config = &core.options.startup().metrics;
        Ok(Self {
            reports: reports::ReportsService::new(transfers.database())?,
            transfers: transfers.clone(),
            bus: core.bus.clone(),
            scrape_token: if config.enabled {
                configured_token(config)
            } else {
                None
            },
            speeds: Arc::default(),
        })
    }

    /// Current live transfer counters supplied by the transfer service.
    pub fn metrics(&self) -> CurrentMetrics {
        self.transfers.metrics()
    }

    fn speed_history(&self) -> SpeedHistory {
        SpeedHistory {
            now: Timestamp::now(),
            samples: self.speeds.locked().iter().copied().collect(),
        }
    }

    /// Records the speeds every second, and publishes the current metrics while the `metrics` topic has subscribers
    /// (a new subscriber gets them at once as its snapshot).
    pub fn start(&self, core: &Core) {
        let transfers = self.transfers.clone();
        let bus = self.bus.clone();
        let shutdown = core.shutdown.clone();
        let speeds = self.speeds.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        let [download, upload] = transfers.speeds();
                        let at = Timestamp::now();
                        record(&mut speeds.locked(), SpeedSample { at, download, upload });
                        bus.publish_with(Topic::Metrics, || Event::Metrics(transfers.metrics()));
                    }
                }
            }
        });
    }
}

/// Adds a sample and drops those older than [`SPEED_WINDOW`].
fn record(speeds: &mut VecDeque<SpeedSample>, sample: SpeedSample) {
    // A clock set back leaves samples from the future: they are out of order now.
    speeds.retain(|old| old.at < sample.at && sample.at - old.at <= SPEED_WINDOW);
    speeds.push_back(sample);
}

/// A transfer metric family: kind, name after the direction, help (`{}` is the direction)
/// and value.
type Family = (
    &'static str,
    &'static str,
    &'static str,
    fn(&DirectionMetrics) -> f64,
);

const FAMILIES: [Family; 10] = [
    (
        "gauge",
        "in_progress_files_current",
        "Current number of in-progress {}",
        |m| m.in_progress.files as f64,
    ),
    (
        "gauge",
        "in_progress_users_current",
        "Current number of unique users with in-progress {}",
        |m| m.in_progress.users as f64,
    ),
    (
        "gauge",
        "in_progress_speed_average_current",
        "Current average speed, in bytes per second, of in-progress {}",
        |m| m.in_progress.average_speed,
    ),
    (
        "gauge",
        "in_progress_speed_total_current",
        "Current total speed, in bytes per second, of in-progress {}",
        |m| m.in_progress.total_speed,
    ),
    (
        "gauge",
        "queued_files_current",
        "Current number of queued {}",
        |m| m.queued.files as f64,
    ),
    (
        "gauge",
        "queued_users_current",
        "Current number of unique users with queued {}",
        |m| m.queued.users as f64,
    ),
    (
        "gauge",
        "queued_bytes_current",
        "Current total size, in bytes, of queued {}",
        |m| m.queued.bytes as f64,
    ),
    (
        "counter",
        "completed_succeeded",
        "Total number of {} that completed successfully",
        |m| m.completed.succeeded as f64,
    ),
    (
        "counter",
        "completed_failed",
        "Total number of {} that failed",
        |m| m.completed.failed as f64,
    ),
    (
        "counter",
        "completed_bytes",
        "Total number of bytes transferred by successfully completed {}",
        |m| m.completed.bytes as f64,
    ),
];

fn render_metrics(current: &CurrentMetrics) -> String {
    let mut text = String::new();
    for (direction, metrics) in [
        ("downloads", &current.downloads),
        ("uploads", &current.uploads),
    ] {
        for (kind, suffix, help, value) in FAMILIES {
            let name = format!("slskr_transfers_{direction}_{suffix}");
            let help = help.replace("{}", direction);
            let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} {kind}");
            let _ = writeln!(text, "{name} {}", value(metrics));
        }
    }
    text
}

async fn current_metrics(_: Authenticated, State(state): State<AppState>) -> Json<CurrentMetrics> {
    Json(state.services.telemetry.metrics())
}

async fn speed_history(_: Authenticated, State(state): State<AppState>) -> Json<SpeedHistory> {
    Json(state.services.telemetry.speed_history())
}

/// Basic credentials, or `None` (no authentication) when neither is configured.
fn configured_token(config: &MetricsConfig) -> Option<String> {
    (!config.username.is_empty() || !config.password.is_empty())
        .then(|| STANDARD.encode(format!("{}:{}", config.username, config.password)))
}

fn scrape_authorized(headers: &HeaderMap, token: Option<&str>) -> bool {
    let Some(token) = token else { return true };
    let Some((scheme, supplied)) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
    else {
        return false;
    };
    scheme.eq_ignore_ascii_case("Basic")
        && constant_time_eq(
            token.as_bytes(),
            supplied.trim_start_matches(' ').as_bytes(),
        )
}

async fn scrape(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !scrape_authorized(&headers, state.services.telemetry.scrape_token.as_deref()) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"metrics\"")],
        )
            .into_response();
    }
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        {
            let mut text = render_metrics(&state.services.telemetry.metrics());
            crate::profiling::render(&mut text);
            text
        },
    )
        .into_response()
}

/// The separate scrape endpoint uses its own configured Basic credentials.
pub fn prometheus_routes(path: &str) -> Router<AppState> {
    Router::new().route(path, get(scrape))
}

pub fn routes() -> Routes {
    reports::routes()
        .get("/api/metrics", current_metrics)
        .get("/api/metrics/speeds", speed_history)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposition_reports_transfer_samples() {
        let mut current = CurrentMetrics::default();
        current.downloads.in_progress.total_speed = 2_048.5;
        current.uploads.completed.succeeded = 7;
        let text = render_metrics(&current);
        let speed = "slskr_transfers_downloads_in_progress_speed_total_current";
        let succeeded = "slskr_transfers_uploads_completed_succeeded";
        assert!(text.contains(&format!("# TYPE {speed} gauge\n{speed} 2048.5\n")));
        assert!(text.contains(&format!("# TYPE {succeeded} counter\n{succeeded} 7\n")));
    }

    #[test]
    fn speeds_keep_the_window_in_order() {
        let sample = |second| SpeedSample {
            at: Timestamp::from_second(second).unwrap(),
            download: 1.0,
            upload: 2.0,
        };
        let mut speeds = VecDeque::new();
        for second in 0..1000 {
            record(&mut speeds, sample(second));
        }
        assert_eq!(speeds.len(), 301);
        assert_eq!(speeds.front(), Some(&sample(699)));
        // The clock was set back.
        record(&mut speeds, sample(900));
        assert_eq!(speeds.back(), Some(&sample(900)));
        assert!(speeds.iter().is_sorted_by_key(|sample| sample.at));
    }

    #[test]
    fn scrape_requires_configured_basic_credentials_unless_unset() {
        let mut auth = MetricsConfig {
            username: "scraper".into(),
            password: "a:b".into(),
            ..Default::default()
        };
        let token = configured_token(&auth);
        let mut headers = HeaderMap::new();
        assert!(!scrape_authorized(&headers, token.as_deref()));
        for (scheme, credentials, allowed) in [
            ("bAsIc", "scraper:a:b", true),
            ("Basic", "scraper:a:c", false),
            ("Basic", "scrapeX:a:b", false),
            ("Bearer", "scraper:a:b", false),
        ] {
            let value = format!("{scheme} {}", STANDARD.encode(credentials));
            headers.insert(header::AUTHORIZATION, value.parse().unwrap());
            assert_eq!(scrape_authorized(&headers, token.as_deref()), allowed);
        }
        headers.insert(header::AUTHORIZATION, "Basic !?".parse().unwrap());
        assert!(!scrape_authorized(&headers, token.as_deref()));
        auth.username.clear();
        auth.password.clear();
        headers.clear();
        assert!(scrape_authorized(
            &headers,
            configured_token(&auth).as_deref()
        ));
    }
}
