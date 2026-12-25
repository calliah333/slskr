mod charts;
mod reports;
pub(crate) use reports::ReportCache;

use std::collections::{HashSet, VecDeque};

use jiff::{SignedDuration, Timestamp};
use leptos::prelude::*;
use leptos_router::components::A;
use slskr_types::{
    telemetry::{
        CurrentMetrics, TransferDirectorySummary, TransferErrorDetail, TransferErrorSummary,
        TransferHistogram, TransferLeaderboard, TransferSummaryReport,
    },
    transfers::{TransferDirection, TransferState},
};
use wasm_bindgen_futures::spawn_local;

use crate::{
    components::app::AppContext,
    config,
    services::util,
    ui::{Alert, Badge, Card, PageHeader, TabItem, Tabs},
};
use charts::{ChartLegend, HistoryChart, Sparkline};

/// The history ranges: label, days back (`None`: everything) and chart buckets.
const PERIODS: [(&str, Option<i64>, usize); 7] = [
    ("24h", Some(1), 24),
    ("7d", Some(7), 84),
    ("30d", Some(30), 60),
    ("90d", Some(90), 90),
    ("180d", Some(180), 90),
    ("1y", Some(365), 100),
    ("All", None, 100),
];

/// One report: `None` while it loads, then its result.
type Slot<T> = RwSignal<Option<Result<T, String>>>;

/// The history reports, each filled independently as its request answers.
#[derive(Clone, Copy, Default)]
struct Reports {
    summary: Slot<TransferSummaryReport>,
    histogram: Slot<TransferHistogram>,
    uploads: Slot<TransferLeaderboard>,
    downloads: Slot<TransferLeaderboard>,
    directories: Slot<Vec<TransferDirectorySummary>>,
    upload_pareto: Slot<Vec<TransferErrorSummary>>,
    download_pareto: Slot<Vec<TransferErrorSummary>>,
    upload_errors: Slot<Vec<TransferErrorDetail>>,
    download_errors: Slot<Vec<TransferErrorDetail>>,
}

impl Reports {
    /// Clears all but the chart, which is loaded first and replaces its own.
    fn clear(self) {
        self.summary.set(None);
        self.uploads.set(None);
        self.downloads.set(None);
        self.directories.set(None);
        self.upload_pareto.set(None);
        self.download_pareto.set(None);
        self.upload_errors.set(None);
        self.download_errors.set(None);
    }
}

struct ReportWindow {
    period: usize,
    start: String,
    end: String,
    requested_summary: bool,
    requested_tabs: HashSet<String>,
}

/// Show the last result while refreshing an older snapshot.
fn fill<T: serde::de::DeserializeOwned + Send + Sync + 'static>(
    slot: Slot<T>,
    generation: StoredValue<u64>,
    current: u64,
    cache: ReportCache,
    period: usize,
    request: reports::ReportRequest<T>,
) {
    let cached = request.cached(cache, period);
    let has_snapshot = cached.is_some();
    let fresh = cached.as_ref().is_some_and(|(_, fresh)| *fresh);
    slot.set(cached.map(|(report, _)| Ok(report)));
    if fresh {
        return;
    }
    spawn_local(async move {
        let result = request.fetch(cache, period).await;
        if generation.try_get_value() == Some(current) && (result.is_ok() || !has_snapshot) {
            let _ = slot.try_set(Some(result.map_err(|error| error.to_string())));
        }
    });
}

fn bytes(report: &TransferSummaryReport, direction: TransferDirection) -> u64 {
    report
        .get(&direction)
        .map_or_default(|states| states.values().map(|summary| summary.total_bytes).sum())
}
fn count(report: &TransferSummaryReport, direction: TransferDirection) -> u64 {
    report
        .get(&direction)
        .map_or_default(|states| states.values().map(|summary| summary.count).sum())
}
fn directory_label(path: &str) -> String {
    let parts = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    parts[parts.len().saturating_sub(2)..].join("/")
}
fn pretty_bytes(bytes: u64) -> String {
    util::format_bytes(bytes as f64)
}

/// The hint of a live tile: files moving and the users they are with.
fn active(files: u64, users: u64) -> String {
    format!(
        "{} active · {}",
        util::group_digits(files),
        util::plural(users, "user", "users")
    )
}

/// A `<time>` with the relative time as text and the full local timestamp as its title.
pub(crate) fn time_ago(time: Timestamp) -> impl IntoView {
    let stamp = time.to_string();
    let full = util::format_date(&stamp);
    view! { <time class="nowrap" datetime=stamp title=full>{util::relative_time(time, Timestamp::now())}</time> }
}

#[component]
pub fn Dashboard() -> impl IntoView {
    let cache = expect_context::<ReportCache>();
    // The range, tab and shown series are remembered across pages and reloads.
    let period_label = util::stored("slskr-overview-range", PERIODS[2].0.to_owned());
    let period = Memo::new(move |_| {
        period_label
            .with(|label| PERIODS.iter().position(|(period, ..)| period == label))
            .unwrap_or(2)
    });
    let data = Reports::default();
    let tab = util::stored("slskr-overview-tab", "users".to_owned());
    // Bumped per load so a slow response for an earlier period cannot overwrite a newer one.
    let generation = StoredValue::new(0_u64);

    Effect::new(move |previous: Option<ReportWindow>| {
        let period = period.get();
        let (_, days, buckets) = PERIODS[period];
        let active_tab = tab.get();
        let previous = previous.filter(|window| window.period == period);
        let new_period = previous.is_none();
        let mut window = previous.unwrap_or_else(|| {
            // Share a window across page visits and sessions for the current minute.
            let now = Timestamp::now();
            let end =
                Timestamp::from_second((now.as_second().div_euclid(60) + 1) * 60).unwrap_or(now);
            let start = days.map_or(Timestamp::UNIX_EPOCH, |days| {
                end - SignedDuration::from_hours(24 * days)
            });
            ReportWindow {
                period,
                start: start.to_string(),
                end: end.to_string(),
                requested_summary: false,
                requested_tabs: HashSet::new(),
            }
        });
        if new_period {
            generation.update_value(|current| *current = current.wrapping_add(1));
            data.clear();
        }
        let current = generation.get_value();
        macro_rules! load {
            ($slot:ident, $report:ident $(, $arg:expr)*) => {{
                let request = reports::$report(&window.start, &window.end $(, $arg)*);
                fill(data.$slot, generation, current, cache, period, request);
            }};
        }
        if new_period {
            load!(histogram, histogram, buckets);
        }
        // Give the chart the first turn on SQLite's transfer connection.
        if data.histogram.with(Option::is_none) {
            return window;
        }
        if !window.requested_summary {
            window.requested_summary = true;
            load!(summary, summary);
        }
        if window.requested_tabs.insert(active_tab.clone()) {
            match active_tab.as_str() {
                "users" => {
                    load!(uploads, leaderboard, "upload", "count");
                    load!(downloads, leaderboard, "download", "count");
                }
                "content" => load!(directories, directories),
                _ => {
                    load!(upload_pareto, error_types, "upload");
                    load!(download_pareto, error_types, "download");
                    load!(upload_errors, errors, "upload");
                    load!(download_errors, errors, "download");
                }
            }
        }
        window
    });

    let period_items = PERIODS
        .iter()
        .map(|(label, ..)| TabItem::new(*label, *label))
        .collect::<Vec<_>>();
    let period_value = Signal::derive(move || PERIODS[period.get()].0.to_owned());
    let pick_period = Callback::new(move |label: String| {
        if PERIODS.iter().any(|(period, ..)| *period == label) {
            period_label.set(label);
        }
    });

    // Which series the history chart shows; its legend sits in the History header.
    let series_visible = util::stored("slskr-overview-series", [true, true]);
    view! {
        <div class="dashboard stack">
            <PageHeader title="Overview"/>
            <LiveStats/>
            <Card title="History" title_id="history-heading"
                class="history" actions=ViewFn::from(move || view! {
                    <ChartLegend visible=series_visible/>
                    <Tabs items=period_items.clone() value=period_value on_change=pick_period label="History range"/>
                })>
                <div class="stack stack--lg">
                    <SummaryStats summary=data.summary/>
                    {move || slot_view(data.histogram.get(), chart_skeleton, |histogram| view! {
                        <HistoryChart histogram errors=false visible=series_visible/>
                    }.into_any())}
                    <div class="stack">
                        <Tabs underline=true label="History reports" value=tab on_change=Callback::new(move |value| tab.set(value))
                            items=vec![
                                TabItem::new("users", "Users").icon("users"),
                                TabItem::new("content", "Content").icon("folder"),
                                TabItem::new("errors", "Errors").icon("circle-alert"),
                            ]/>
                        {move || match tab.get().as_str() {
                            "users" => leaderboard_view(data.uploads, data.downloads).into_any(),
                            "content" => directories_view(data.directories).into_any(),
                            _ => errors_view(data).into_any(),
                        }}
                    </div>
                </div>
            </Card>
        </div>
    }
}

/// The slot's content: a skeleton while loading, an alert on failure, `ready` once loaded.
fn slot_view<T>(
    value: Option<Result<T, String>>,
    loading: impl FnOnce() -> AnyView,
    ready: impl FnOnce(T) -> AnyView,
) -> AnyView {
    match value {
        None => loading(),
        Some(Err(error)) => view! {
            <Alert variant="warning" title="This report could not be loaded">{error}</Alert>
        }
        .into_any(),
        Some(Ok(value)) => ready(value),
    }
}

fn chart_skeleton() -> AnyView {
    view! {
        <div class="chart chart--loading" role="status" aria-label="Loading chart">
            <span class="skeleton chart__skeleton"></span>
        </div>
    }
    .into_any()
}

fn table_skeleton(columns: usize) -> AnyView {
    view! {
        <div class="table-wrap" role="status" aria-label="Loading report">
            <table class="table table--compact">
                <tbody>
                    {(0..4).map(|_| view! {
                        <tr>{(0..columns).map(|_| view! { <td><span class="skeleton report-skeleton"></span></td> }).collect_view()}</tr>
                    }).collect_view()}
                </tbody>
            </table>
        </div>
    }
    .into_any()
}

#[component]
fn SummaryStats(summary: Slot<TransferSummaryReport>) -> impl IntoView {
    let tile = move |label: &'static str,
                     values: fn(&TransferSummaryReport) -> (String, String)| {
        view! {
            <div class="stat summary-stat">
                <div class="stat__label">{label}</div>
                {move || match summary.get() {
                    Some(Ok(report)) => {
                        let (value, hint) = values(&report);
                        view! {
                            <div class="stat__value stat__value--lg">{value}</div>
                            <div class="stat__hint">{hint}</div>
                        }.into_any()
                    }
                    Some(Err(_)) => view! { <div class="stat__value stat__value--lg muted">"—"</div><div class="stat__hint">"Unavailable"</div> }.into_any(),
                    None => view! {
                        <span class="skeleton summary-stat__skeleton" role="status" aria-label="Loading"></span>
                        <span class="skeleton summary-stat__skeleton summary-stat__skeleton--hint"></span>
                    }.into_any(),
                }}
            </div>
        }
    };
    view! {
        <div class="stats summary-stats" aria-label="Period summary">
            {tile("Downloaded", |report| (
                pretty_bytes(bytes(report, TransferDirection::Download)),
                util::plural(count(report, TransferDirection::Download), "file", "files"),
            ))}
            {tile("Uploaded", |report| (
                pretty_bytes(bytes(report, TransferDirection::Upload)),
                util::plural(count(report, TransferDirection::Upload), "file", "files"),
            ))}
            {tile("Share ratio", |report| {
                let down = bytes(report, TransferDirection::Download);
                let up = bytes(report, TransferDirection::Upload);
                let ratio = match (up, down) { (_, 0) => "—".to_owned(), (up, down) if up > 0 && (up as f64) < down as f64 * 0.01 => "< 0.01".to_owned(), (up, down) => format!("{:.2}", up as f64 / down as f64) };
                (ratio, String::new())
            })}
            {tile("Distinct peers", |report| {
                let peers = |direction| report.get(&direction)
                    .and_then(|states| states.get(&TransferState::Succeeded))
                    .map_or(0, |summary| summary.distinct_users);
                let down = peers(TransferDirection::Download);
                let up = peers(TransferDirection::Upload);
                (format!("{down} down · {up} up"), String::new())
            })}
        </div>
    }
}

/// Samples of the live speed kept for the sparklines (one per metrics push, about 1s).
const SPARK_SAMPLES: usize = 60;

/// Live transfer tiles: speed with active files, and queued files, per direction, from the live
/// metrics the daemon pushes over the events socket.
#[component]
fn LiveStats() -> impl IntoView {
    let metrics = expect_context::<AppContext>().metrics;
    let history = RwSignal::new(VecDeque::<(f64, f64)>::with_capacity(SPARK_SAMPLES));
    Effect::new(move |_| {
        let sample = metrics.with(|m| {
            (
                m.downloads.in_progress.total_speed,
                m.uploads.in_progress.total_speed,
            )
        });
        history.update(|history| {
            if history.len() == SPARK_SAMPLES {
                history.pop_front();
            }
            history.push_back(sample);
        });
    });
    let spark = move |upload: bool| {
        Signal::derive(move || {
            history.with(|history| {
                history
                    .iter()
                    .map(|(down, up)| if upload { *up } else { *down })
                    .collect::<Vec<_>>()
            })
        })
    };
    let tile = move |label: &'static str, value: fn(&CurrentMetrics) -> String, extra: AnyView| {
        view! {
            <div class="stat live-stat">
                <div class="stat__label">{label}</div>
                <div class="stat__value stat__value--lg">{move || metrics.with(value)}</div>
                {extra}
            </div>
        }
    };
    let hint = move |text: fn(&CurrentMetrics) -> String| {
        view! { <div class="stat__hint">{move || metrics.with(text)}</div> }.into_any()
    };
    view! {
        <section class="stats live-stats" aria-label="Live transfers">
            {tile("Downloading", |m| util::format_speed(m.downloads.in_progress.total_speed),
                view! {
                    {hint(|m| active(m.downloads.in_progress.files, m.downloads.in_progress.users))}
                    <Sparkline values=spark(false) class="series-download"/>
                }.into_any())}
            {tile("Queued downloads", |m| util::group_digits(m.downloads.queued.files),
                hint(|m| format!("{} · {}", pretty_bytes(m.downloads.queued.bytes), util::plural(m.downloads.queued.users, "user", "users"))))}
            {tile("Uploading", |m| util::format_speed(m.uploads.in_progress.total_speed),
                view! {
                    {hint(|m| active(m.uploads.in_progress.files, m.uploads.in_progress.users))}
                    <Sparkline values=spark(true) class="series-upload"/>
                }.into_any())}
            {tile("Queued uploads", |m| util::group_digits(m.uploads.queued.files),
                hint(|m| format!("{} · {}", pretty_bytes(m.uploads.queued.bytes), util::plural(m.uploads.queued.users, "user", "users"))))}
        </section>
    }
}

/// A report under the chart: its title (with `tabs` beside it) over `content`.
fn report(
    title: &'static str,
    tabs: Option<AnyView>,
    content: impl IntoView + 'static,
) -> impl IntoView {
    let row = tabs.is_some();
    view! {
        <section class="report">
            <div class="report__head" class:report__head--row=row>
                <h3 class="report__title">{title}</h3>
                {tabs}
            </div>
            {content}
        </section>
    }
}

/// A report's table: [`slot_view`] with a skeleton of its columns while loading, then the
/// `head` columns (`(class, label)`) and a row per item, or `empty` without items.
fn report_table<T>(
    value: Option<Result<Vec<T>, String>>,
    head: &'static [(&'static str, &'static str)],
    empty: &'static str,
    row: impl Fn(usize, T) -> AnyView,
) -> AnyView {
    let columns = head.len();
    slot_view(
        value,
        || table_skeleton(columns),
        |rows| {
            view! {
        <div class="table-wrap">
            <table class="table table--compact">
                <thead><tr>
                    {head.iter().map(|&(class, label)| view! { <th class=(!class.is_empty()).then_some(class)>{label}</th> }).collect_view()}
                </tr></thead>
                <tbody>
                    {if rows.is_empty() {
                        view! { <tr class="empty-row"><td colspan=columns.to_string()>{empty}</td></tr> }.into_any()
                    } else {
                        rows.into_iter().enumerate().map(|(index, item)| row(index, item)).collect_view().into_any()
                    }}
                </tbody>
            </table>
        </div>
    }.into_any()
        },
    )
}

fn leaderboard_view(
    uploads: Slot<TransferLeaderboard>,
    downloads: Slot<TransferLeaderboard>,
) -> impl IntoView {
    let section = move |title: &'static str, slot: Slot<TransferLeaderboard>| {
        report(title, None, move || {
            const HEAD: &[(&str, &str)] = &[
                ("", "User"),
                ("num", "Files"),
                ("num", "Size"),
                ("num", "Avg speed"),
            ];
            report_table(slot.get(), HEAD, "No transfers in this period", |_, row| {
                let username = row.username.unwrap_or_default();
                let href = format!(
                    "{}/users?username={}",
                    config::url_base(),
                    util::encode_uri_component(&username)
                );
                view! {
                    <tr>
                        <td class="report__user"><A href=href attr:class="truncate">{username}</A></td>
                        <td class="num">{util::group_digits(row.count)}</td>
                        <td class="num">{pretty_bytes(row.total_bytes)}</td>
                        <td class="num">{util::format_speed(row.average_speed)}</td>
                    </tr>
                }
                .into_any()
            })
        })
    };
    view! {
        <div class="grid grid--2 reports-grid">
            {section("Users you uploaded to most", uploads)}
            {section("Users you downloaded from most", downloads)}
        </div>
    }
}

fn directories_view(directories: Slot<Vec<TransferDirectorySummary>>) -> impl IntoView {
    const HEAD: &[(&str, &str)] = &[
        ("shrink num", "#"),
        ("", "Folder"),
        ("num", "Downloads"),
        ("num", "Users"),
    ];
    report("Your most downloaded folders", None, move || {
        report_table(
            directories.get(),
            HEAD,
            "No data for this period",
            |index, row| {
                let path = row.directory.unwrap_or_default();
                let label = directory_label(&path);
                view! {
                <tr>
                    <td class="num muted">{index + 1}</td>
                    <td class="report__path"><span class="mono truncate" title=path>{label}</span></td>
                    <td class="num">{util::group_digits(row.count)}</td>
                    <td class="num">{util::group_digits(row.distinct_users)}</td>
                </tr>
            }
            .into_any()
            },
        )
    })
}

fn direction_badge(direction: TransferDirection) -> impl IntoView {
    match direction {
        TransferDirection::Download => {
            view! { <Badge variant="primary" icon="arrow-down" text="Download"/> }
        }
        TransferDirection::Upload => {
            view! { <Badge variant="neutral" icon="arrow-up" text="Upload"/> }
        }
    }
}

fn direction_tabs(value: RwSignal<String>, label: &'static str) -> Option<AnyView> {
    Some(view! {
        <Tabs label=label value=value on_change=Callback::new(move |picked| value.set(picked))
            items=vec![TabItem::new("All", "All"), TabItem::new("Upload", "Uploads"), TabItem::new("Download", "Downloads")]/>
    }.into_any())
}

/// The rows of a report with their direction: both, merged by `order` and cut to ten, when
/// showing all.
fn pick<T: Clone + Send + Sync + 'static>(
    direction: &str,
    uploads: Slot<Vec<T>>,
    downloads: Slot<Vec<T>>,
    order: fn(&mut Vec<(TransferDirection, T)>),
) -> Option<Result<Vec<(TransferDirection, T)>, String>> {
    let rows = |slot: Slot<Vec<T>>, direction: TransferDirection| {
        let tag = |rows: Vec<T>| rows.into_iter().map(|row| (direction, row)).collect();
        slot.get().map(|rows| rows.map(tag))
    };
    let uploads = || rows(uploads, TransferDirection::Upload);
    let downloads = || rows(downloads, TransferDirection::Download);
    match direction {
        "Upload" => uploads(),
        "Download" => downloads(),
        _ => match (uploads(), downloads()) {
            (Some(Err(error)), _) | (_, Some(Err(error))) => Some(Err(error)),
            (Some(Ok(mut both)), Some(Ok(more))) => {
                both.extend(more);
                order(&mut both);
                both.truncate(10);
                Some(Ok(both))
            }
            _ => None,
        },
    }
}

fn errors_view(data: Reports) -> impl IntoView {
    const PARETO: &[(&str, &str)] = &[
        ("", "Error"),
        ("", "Direction"),
        ("num", "Count"),
        ("num", "Users"),
    ];
    const RECENT: &[(&str, &str)] = &[
        ("", "When"),
        ("", "Direction"),
        ("", "User"),
        ("", "File"),
        ("", "Error"),
    ];
    let pareto_direction = util::stored("slskr-overview-error-types", "All".to_owned());
    let recent_direction = util::stored("slskr-overview-recent-errors", "All".to_owned());
    let pareto = move || {
        let rows = pick(
            &pareto_direction.get(),
            data.upload_pareto,
            data.download_pareto,
            |rows| rows.sort_by_key(|(_, row)| std::cmp::Reverse(row.count)),
        );
        report_table(
            rows,
            PARETO,
            "No errors in this period",
            |_, (direction, row)| {
                let error = row.error.unwrap_or_default();
                view! {
                <tr>
                    <td class="report__error"><span class="truncate" title=error>{util::truncate(&error, 160)}</span></td>
                    <td>{direction_badge(direction)}</td>
                    <td class="num">{util::group_digits(row.count)}</td>
                    <td class="num">{util::group_digits(row.distinct_users)}</td>
                </tr>
            }
            .into_any()
            },
        )
    };
    let recent = move || {
        let rows = pick(
            &recent_direction.get(),
            data.upload_errors,
            data.download_errors,
            |rows| rows.sort_by_key(|(_, row)| std::cmp::Reverse(row.ended_at)),
        );
        report_table(rows, RECENT, "No errors in this period", |_, (_, row)| {
            let exception = row.error.unwrap_or_default();
            let basename = util::get_file_name(&row.filename).to_owned();
            view! {
                <tr>
                    <td class="muted">{row.ended_at.map_or_else(|| "—".into_any(), |time| time_ago(time).into_any())}</td>
                    <td>{direction_badge(row.direction)}</td>
                    <td class="nowrap">{row.username}</td>
                    <td class="report__file"><span class="truncate" title=row.filename>{basename}</span></td>
                    <td class="report__error"><span class="truncate" title=exception>{util::truncate(&exception, 160)}</span></td>
                </tr>
            }
            .into_any()
        })
    };
    view! {
        <div class="stack stack--lg">
            {move || slot_view(data.histogram.get(), chart_skeleton, |histogram| view! {
                <HistoryChart histogram errors=true/>
            }.into_any())}
            {report("Failures by error", direction_tabs(pareto_direction, "Error type direction"), pareto)}
            {report("Recent failed transfers", direction_tabs(recent_direction, "Recent error direction"), recent)}
        </div>
    }
}
