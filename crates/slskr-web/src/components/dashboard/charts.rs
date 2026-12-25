//! The transfer history chart: stacked bars per histogram bucket (downloads below uploads),
//! HTML axis labels in theme text colours, a toggleable legend and a hover tooltip.
//! Series colours come from `--chart-download` / `--chart-upload` (pages/search.css).

use jiff::{SignedDuration, Timestamp};
use leptos::prelude::*;
use slskr_types::{
    telemetry::{TransferHistogram, TransferSummaryReport},
    transfers::{TransferDirection, TransferState},
};

use crate::{
    components::app::{AppContext, SPEED_WINDOW, SpeedSample},
    services::util,
    ui::EmptyState,
};

#[derive(Clone, Copy)]
struct Series {
    key: TransferDirection,
    label: &'static str,
    class: &'static str,
}

/// Bottom to top. Colour follows the direction in both charts.
fn series(errors: bool) -> [Series; 2] {
    [
        Series {
            key: TransferDirection::Download,
            label: if errors {
                "Download errors"
            } else {
                "Downloaded"
            },
            class: "chart__swatch--download",
        },
        Series {
            key: TransferDirection::Upload,
            label: if errors { "Upload errors" } else { "Uploaded" },
            class: "chart__swatch--upload",
        },
    ]
}

fn value(report: &TransferSummaryReport, direction: TransferDirection, errors: bool) -> f64 {
    let Some(states) = report.get(&direction) else {
        return 0.0;
    };
    let amount: u64 = if errors {
        [
            TransferState::Errored,
            TransferState::Cancelled,
            TransferState::TimedOut,
        ]
        .iter()
        .filter_map(|state| states.get(state))
        .map(|summary| summary.count)
        .sum()
    } else {
        states.values().map(|summary| summary.total_bytes).sum()
    };
    amount as f64
}

const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];

/// A 1/2/5 × 10ⁿ step that splits `range` into about `ticks` parts.
fn nice_step(range: f64, ticks: f64) -> f64 {
    let raw = (range / ticks).max(f64::MIN_POSITIVE);
    let magnitude = 10f64.powf(raw.log10().floor());
    let normal = raw / magnitude;
    let nice = [1.0, 2.0, 5.0].into_iter().find(|nice| normal <= *nice);
    nice.unwrap_or(10.0) * magnitude
}

fn trim_number(value: f64) -> String {
    let text = format!("{value:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// The y scale: its top value and the tick labels from 0 up, with round numbers in one unit.
struct Scale {
    top: f64,
    ticks: Vec<(f64, String)>,
}

fn scale(maximum: f64, bytes: bool) -> Scale {
    let maximum = maximum.max(1.0);
    let (unit, name) = if bytes {
        let power = ((maximum.ln() / 1024f64.ln()).floor() as usize).min(UNITS.len() - 1);
        (1024f64.powi(power as i32), UNITS[power])
    } else {
        (1.0, "")
    };
    let scaled = maximum / unit;
    let mut step = nice_step(scaled, 4.0);
    if !bytes {
        step = step.max(1.0);
    }
    let steps = (scaled / step).ceil().max(1.0) as usize;
    let ticks = (0..=steps)
        .map(|index| {
            let tick = index as f64 * step;
            let label = if bytes {
                format!("{} {name}", trim_number(tick))
            } else {
                trim_number(tick)
            };
            (tick * unit, label)
        })
        .collect();
    Scale {
        top: steps as f64 * step * unit,
        ticks,
    }
}

fn format_amount(amount: f64, bytes: bool) -> String {
    if bytes {
        util::format_bytes(amount)
    } else {
        (amount as u64).to_string()
    }
}

/// Axis and tooltip date formats for the span shown.
fn date_formats(first: Timestamp, last: Timestamp) -> (&'static str, &'static str) {
    let span = last - first;
    if span <= SignedDuration::from_hours(24 * 2) {
        ("%H:%M", "%b %-d, %H:%M")
    } else if span <= SignedDuration::from_hours(24 * 14) {
        ("%a %-d", "%a %b %-d, %H:%M")
    } else if span <= SignedDuration::from_hours(24 * 100) {
        ("%b %-d", "%b %-d, %H:%M")
    } else if span <= SignedDuration::from_hours(24 * 400) {
        ("%b %-d", "%b %-d, %Y")
    } else {
        ("%b %Y", "%b %-d, %Y")
    }
}

/// The series toggles. With `totals`, each also shows its total over the period.
fn legend_items(
    errors: bool,
    visible: RwSignal<[bool; 2]>,
    totals: Option<[String; 2]>,
) -> impl IntoView {
    series(errors)
        .into_iter()
        .enumerate()
        .map(|(index, series)| {
            let total = totals.as_ref().map(|totals| totals[index].clone());
            view! {
                <button type="button" class="chart__legend-item"
                    aria-pressed=move || visible.with(|shown| shown[index]).to_string()
                    title=move || if visible.with(|shown| shown[index]) { format!("Hide {}", series.label) } else { format!("Show {}", series.label) }
                    on:click=move |_| visible.update(|shown| {
                        // Keep at least one series on.
                        if !shown[index] || shown[1 - index] { shown[index] = !shown[index]; }
                    })>
                    <span class=format!("chart__swatch {}", series.class) aria-hidden="true"></span>
                    {series.label}
                    {total.map(|total| view! { <span class="chart__legend-total tabular">{total}</span> })}
                </button>
            }
        })
        .collect_view()
}

/// The legend of a [`HistoryChart`] given `visible`, for a spot outside the chart (the
/// History header, where the totals already stand in the cards above the chart).
#[component]
pub fn ChartLegend(visible: RwSignal<[bool; 2]>) -> impl IntoView {
    view! {
        <div class="chart__legend" role="group" aria-label="Chart series">
            {legend_items(false, visible, None)}
        </div>
    }
}

/// `visible`: which series are shown, when the legend is drawn elsewhere ([`ChartLegend`]);
/// without it the chart draws its own legend, with totals.
#[component]
pub fn HistoryChart(
    histogram: TransferHistogram,
    errors: bool,
    #[prop(optional)] visible: Option<RwSignal<[bool; 2]>>,
) -> impl IntoView {
    let own_legend = visible.is_none();
    let definitions = series(errors);
    let stamps = histogram.keys().copied().collect::<Vec<_>>();
    let amounts = histogram
        .values()
        .map(|report| definitions.map(|series| value(report, series.key, errors)))
        .collect::<Vec<_>>();
    let empty = amounts.iter().flatten().all(|amount| *amount <= 0.0);
    let title = if errors {
        "Failed transfers over time"
    } else {
        "Transfer volume over time"
    };
    if empty {
        let message = if errors {
            "No failed transfers in this period"
        } else {
            "No transfers in this period"
        };
        return view! {
            <div class="chart chart--empty" aria-label=title>
                <EmptyState icon="chart-column" title=message/>
            </div>
        }
        .into_any();
    }
    let bytes = !errors;
    let count = amounts.len();
    let amounts = StoredValue::new(amounts);
    let stamps = StoredValue::new(stamps);
    let visible = visible.unwrap_or_else(|| RwSignal::new([true, true]));
    let hovered = RwSignal::new(None::<usize>);
    let (axis_format, tip_format) = stamps.with_value(|stamps| {
        date_formats(
            stamps.first().copied().unwrap_or_default(),
            stamps.last().copied().unwrap_or_default(),
        )
    });
    let scale = Memo::new(move |_| {
        let shown = visible.get();
        let maximum = amounts.with_value(|amounts| {
            amounts
                .iter()
                .map(|row| {
                    row.iter()
                        .zip(shown)
                        .filter(|(_, on)| *on)
                        .map(|(value, _)| *value)
                        .sum::<f64>()
                })
                .fold(0.0, f64::max)
        });
        let scale = scale(maximum, bytes);
        (scale.top, scale.ticks)
    });
    let totals = amounts.with_value(|amounts| {
        [0, 1].map(|index| amounts.iter().map(|row| row[index]).sum::<f64>())
    });
    let summary = format!(
        "{title}: {} {}, {} {}",
        definitions[0].label.to_lowercase(),
        format_amount(totals[0], bytes),
        definitions[1].label.to_lowercase(),
        format_amount(totals[1], bytes),
    );
    let percent = move |amount: f64| {
        let top = scale.with(|(top, _)| *top);
        (amount / top * 100.0).clamp(0.0, 100.0)
    };
    // About five date labels; the 2nd and 4th are hidden on phones.
    let labels = {
        let wanted = count.clamp(1, 5);
        let last = wanted - 1;
        (0..wanted)
            .map(|k| {
                if wanted == 1 {
                    0
                } else {
                    (k * (count - 1) + last / 2) / last
                }
            })
            .enumerate()
            .map(|(position, index)| {
                let text = stamps.with_value(|stamps| {
                    util::local(stamps[index]).strftime(axis_format).to_string()
                });
                let class = match position {
                    0 => "chart__x-label chart__x-label--start",
                    p if p == last => "chart__x-label chart__x-label--end",
                    p if p % 2 == 1 => "chart__x-label hide-sm",
                    _ => "chart__x-label",
                };
                let left = format!("{}%", (index as f64 + 0.5) / count as f64 * 100.0);
                view! { <span class=class style:left=left>{text}</span> }
            })
            .collect_view()
    };

    view! {
        <figure class="chart" aria-label=title>
            {own_legend.then(|| view! {
                <div class="chart__legend" role="group" aria-label="Series">
                    {legend_items(errors, visible, Some(totals.map(|total| format_amount(total, bytes))))}
                </div>
            })}
            <div class="chart__body">
                <div class="chart__y" aria-hidden="true">
                    {move || scale.with(|(top, ticks)| {
                        let top = *top;
                        ticks.iter().map(|(tick, label)| {
                            let bottom = tick / top * 100.0;
                            view! { <span class="chart__y-label tabular" style:bottom=format!("{bottom}%")>{label.clone()}</span> }
                        }).collect_view()
                    })}
                </div>
                <div class="chart__plot" role="img" aria-label=summary on:mouseleave=move |_| hovered.set(None)>
                    {move || scale.with(|(top, ticks)| {
                        let top = *top;
                        ticks.iter().map(|(tick, _)| {
                            let bottom = tick / top * 100.0;
                            view! { <span class="chart__grid" class:chart__grid--base=*tick == 0.0 style:bottom=format!("{bottom}%")></span> }
                        }).collect_view()
                    })}
                    <div class="chart__bars">
                        {(0..count).map(|index| {
                            let row = amounts.with_value(|amounts| amounts[index]);
                            view! {
                                <div class="chart__col" class:is-hovered=move || hovered.get() == Some(index)
                                    on:mouseenter=move |_| hovered.set(Some(index))
                                    on:click=move |_| hovered.set(Some(index))>
                                    {definitions.iter().enumerate().map(|(slot, series)| {
                                        let class = format!("chart__bar {}", series.class);
                                        let amount = row[slot];
                                        view! {
                                            <span class=class
                                                style:height=move || {
                                                    let shown = visible.with(|shown| shown[slot]);
                                                    format!("{}%", if shown { percent(amount) } else { 0.0 })
                                                }
                                                class:is-empty=move || amount <= 0.0 || !visible.with(|shown| shown[slot])></span>
                                        }
                                    }).collect_view()}
                                </div>
                            }
                        }).collect_view()}
                    </div>
                    {move || hovered.get().map(|index| {
                        let row = amounts.with_value(|amounts| amounts[index]);
                        let when = stamps.with_value(|stamps| util::local(stamps[index]).strftime(tip_format).to_string());
                        let x = (index as f64 + 0.5) / count as f64 * 100.0;
                        let (side, offset) = if x > 50.0 { ("right", 100.0 - x) } else { ("left", x) };
                        let style = format!("{side}: calc({offset}% - 0.5rem)");
                        view! {
                            <div class="chart__tooltip" style=style role="presentation">
                                <div class="chart__tooltip-title">{when}</div>
                                {definitions.iter().enumerate().filter(|(slot, _)| visible.with(|shown| shown[*slot])).map(|(slot, series)| view! {
                                    <div class="chart__tooltip-row">
                                        <span class=format!("chart__swatch {}", series.class) aria-hidden="true"></span>
                                        <span class="grow">{series.label}</span>
                                        <span class="font-medium tabular">{format_amount(row[slot], bytes)}</span>
                                    </div>
                                }).collect_view()}
                            </div>
                        }
                    })}
                </div>
                <div class="chart__x" aria-hidden="true">{labels}</div>
            </div>
            <figcaption class="sr-only">{title}</figcaption>
        </figure>
    }
    .into_any()
}

/// Samples further apart than this are not joined: the connection was lost in between.
const SPEED_GAP: SignedDuration = SignedDuration::from_secs(5);

/// The live speed over [`SPEED_WINDOW`], newest at the right edge: a line with its area, and
/// the sample nearest to the pointer in a tooltip.
#[component]
pub fn SpeedChart(direction: TransferDirection) -> impl IntoView {
    const HEIGHT: f64 = 100.0;
    let speeds = expect_context::<AppContext>().speeds;
    let [download, upload] = series(false);
    let (series, line) = match direction {
        TransferDirection::Download => (download, "series-download"),
        TransferDirection::Upload => (upload, "series-upload"),
    };
    let label = match direction {
        TransferDirection::Download => "Download speed",
        TransferDirection::Upload => "Upload speed",
    };
    let value = move |sample: &SpeedSample| match direction {
        TransferDirection::Download => sample.download,
        TransferDirection::Upload => sample.upload,
    };
    let peak =
        Memo::new(move |_| speeds.with(|speeds| speeds.iter().map(value).fold(0.0, f64::max)));
    // Percent of the width and of the height, from the top left.
    let place = move |sample: &SpeedSample, newest: Timestamp| {
        let age = (newest - sample.at).as_secs_f64();
        let share = value(sample) / peak.get().max(1.0);
        (
            100.0 - age / SPEED_WINDOW.as_secs_f64() * 100.0,
            // Room for the line's own width at both ends.
            HEIGHT - 3.0 - share * (HEIGHT - 6.0),
        )
    };
    let paths = Memo::new(move |_| {
        speeds.with(|speeds| {
            let (mut line, mut area) = (String::new(), String::new());
            let Some(newest) = speeds.back().map(|sample| sample.at) else {
                return (line, area);
            };
            let mut previous = None::<(Timestamp, f64)>;
            for sample in speeds {
                let (x, y) = place(sample, newest);
                match previous {
                    Some((at, _)) if sample.at - at <= SPEED_GAP => {
                        line.push_str(&format!("L{x:.2} {y:.1}"));
                        area.push_str(&format!("L{x:.2} {y:.1}"));
                    }
                    _ => {
                        if let Some((_, end)) = previous {
                            area.push_str(&format!("L{end:.2} {HEIGHT}Z"));
                        }
                        line.push_str(&format!("M{x:.2} {y:.1}"));
                        area.push_str(&format!("M{x:.2} {HEIGHT}L{x:.2} {y:.1}"));
                    }
                }
                previous = Some((sample.at, x));
            }
            if let Some((_, end)) = previous {
                area.push_str(&format!("L{end:.2} {HEIGHT}Z"));
            }
            (line, area)
        })
    });
    // Where the pointer is, as a share of the width: the chart moves on below it.
    let pointer = RwSignal::new(None::<f64>);
    let track = move |event: leptos::ev::PointerEvent| {
        let Some(element) = util::current_element(&event) else {
            return;
        };
        let bounds = element.get_bounding_client_rect();
        if bounds.width() > 0.0 {
            let x = (f64::from(event.client_x()) - bounds.left()) / bounds.width();
            pointer.set(Some(x.clamp(0.0, 1.0)));
        }
    };
    let nearest = move || {
        let age = (1.0 - pointer.get()?) * SPEED_WINDOW.as_secs_f64();
        speeds.with(|speeds| {
            let newest = speeds.back()?.at;
            let distance = |sample: &SpeedSample| ((newest - sample.at).as_secs_f64() - age).abs();
            speeds
                .iter()
                .min_by(|a, b| distance(a).total_cmp(&distance(b)))
                .map(|sample| (*sample, newest))
        })
    };
    view! {
        <div class=format!("speed-chart {line}") role="img"
            aria-label=move || format!("{label} over the last 5 minutes, peak {}", util::format_speed(peak.get()))
            on:pointermove=track on:pointerdown=track
            on:pointerleave=move |_| pointer.set(None) on:pointercancel=move |_| pointer.set(None)>
            <svg class="speed-chart__plot" viewBox="0 0 100 100" preserveAspectRatio="none" aria-hidden="true">
                <path class="speed-chart__area" d=move || paths.with(|(_, area)| area.clone())/>
                <path d=move || paths.with(|(line, _)| line.clone()) fill="none" stroke="currentColor" stroke-width="1.5"
                    vector-effect="non-scaling-stroke" stroke-linejoin="round" stroke-linecap="round"/>
            </svg>
            {move || nearest().map(|(sample, newest)| {
                let (x, y) = place(&sample, newest);
                let (side, offset) = if x > 50.0 { ("right", 100.0 - x) } else { ("left", x) };
                let time = util::local(sample.at).strftime("%H:%M:%S").to_string();
                let when = match (newest - sample.at).as_secs() {
                    0 => format!("{time} · now"),
                    age @ 1..60 => format!("{time} · {age}s ago"),
                    age => format!("{time} · {}m {}s ago", age / 60, age % 60),
                };
                view! {
                    <span class="speed-chart__line" style:left=format!("{x}%")></span>
                    <span class="speed-chart__dot" style:left=format!("{x}%") style:top=format!("{y}%")></span>
                    <div class="chart__tooltip" style=format!("{side}: {offset}%") role="presentation">
                        <div class="chart__tooltip-title tabular">{when}</div>
                        <div class="chart__tooltip-row">
                            <span class=format!("chart__swatch {}", series.class) aria-hidden="true"></span>
                            <span class="grow">{label}</span>
                            <span class="font-medium tabular">{util::format_speed(value(&sample))}</span>
                        </div>
                    </div>
                }
            })}
        </div>
        <div class="speed-chart__scale" aria-hidden="true">
            <span>"5 min ago"</span>
            <span class="tabular">{move || format!("Peak {}", util::format_speed(peak.get()))}</span>
            <span>"Now"</span>
        </div>
    }
}
