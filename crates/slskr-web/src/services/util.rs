//! Formatting and browser helpers.

use jiff::{
    Timestamp, ZonedDateTime,
    tz::{Offset, TimeZone},
};
use wasm_bindgen::{JsCast, JsValue};

const SIZES: [&str; 9] = ["B", "KB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB"];

/// `value` rounded to `decimals`, ties away from zero (like JavaScript's `toFixed`).
fn round_fixed(value: f64, decimals: usize) -> f64 {
    let scale = 10f64.powi(decimals as i32);
    (value * scale).round() / scale
}

/// Formats a duration in seconds as `MM:SS`, or `HH:MM:SS` from one hour (hours wrap at 24).
pub fn format_seconds(seconds: f64) -> String {
    if !seconds.is_finite() {
        return "Invalid Date".to_string();
    }
    let total = (seconds.trunc() as i64).rem_euclid(86_400);
    let (hours, minutes, secs) = (total / 3_600, (total % 3_600) / 60, total % 60);
    if seconds >= 3_600.0 {
        format!("{hours:02}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

/// Converts `bytes` to `unit` (`"KB"`, ... `"YB"`) rounded to `decimals`; `"{bytes} B"`
/// for `"B"`.
pub fn format_bytes_as_unit(bytes: f64, unit: &str, decimals: usize) -> String {
    match SIZES.iter().position(|size| *size == unit) {
        Some(0) => format!("{bytes} B"),
        Some(power) => round_fixed(bytes / 1_024f64.powi(power as i32), decimals).to_string(),
        None => "NaN".to_string(),
    }
}

/// Formats a byte count with two decimals, e.g. `1.18 MB`.
pub fn format_bytes(bytes: f64) -> String {
    format_bytes_with(bytes, 2)
}

/// Formats a byte count with `decimals` decimals; `0 B` below one byte or when not finite.
pub fn format_bytes_with(bytes: f64, decimals: usize) -> String {
    if !(1.0..f64::INFINITY).contains(&bytes) {
        return "0 B".to_string();
    }
    let index = ((bytes.ln() / 1_024f64.ln()).floor() as usize).min(SIZES.len() - 1);
    let number = round_fixed(bytes / 1_024f64.powi(index as i32), decimals);
    format!("{number} {}", SIZES[index])
}

/// Formats a transfer speed with one decimal, e.g. `1.2 MB/s`; `0 B/s` below 1 B/s.
pub fn format_speed(bytes_per_second: f64) -> String {
    format!("{}/s", format_bytes_with(bytes_per_second, 1))
}

/// `new Date(date).toLocaleString()` in the browser's locale.
pub fn format_date(date: &str) -> String {
    let value = js_sys::Date::new(&JsValue::from_str(date));
    js_sys::Reflect::get(&value, &JsValue::from_str("toLocaleString"))
        .ok()
        .and_then(|function| function.dyn_into::<js_sys::Function>().ok())
        .and_then(|function| function.call0(&value).ok())
        .and_then(|result| result.as_string())
        .unwrap_or_default()
}

/// `time` in the browser's time zone (UTC outside a browser, as in unit tests).
pub fn local(time: Timestamp) -> ZonedDateTime {
    time.to_zoned_datetime(TimeZone::fixed(local_offset(time)))
}

#[cfg(target_arch = "wasm32")]
fn local_offset(time: Timestamp) -> Offset {
    let date = js_sys::Date::new(&JsValue::from_f64(time.as_millisecond() as f64));
    // `getTimezoneOffset` is the minutes UTC is ahead of local time.
    Offset::from_seconds((-date.get_timezone_offset() * 60.0) as i32).unwrap_or(Offset::UTC)
}

#[cfg(not(target_arch = "wasm32"))]
fn local_offset(_: Timestamp) -> Offset {
    Offset::UTC
}

/// How long ago `time` was, compactly for tables and notes: "just now" (under 45s),
/// "5m ago" (under an hour), "3h ago" (under a day), "2d ago" (under a week), then the
/// local date ("Nov 3, 2026"). Future times read "in 30s", "in 5m", "in 3h", "in 2d".
pub fn relative_time(time: Timestamp, now: Timestamp) -> String {
    let seconds = (now - time).as_secs();
    let (amount, future) = (seconds.unsigned_abs(), seconds < 0);
    let span = match (amount, future) {
        (0..45, false) => return "just now".to_owned(),
        (0..60, true) => format!("{amount}s"),
        (0..3_600, _) => format!("{}m", (amount / 60).max(1)),
        (3_600..86_400, _) => format!("{}h", amount / 3_600),
        (86_400..604_800, _) => format!("{}d", amount / 86_400),
        _ => return local(time).strftime("%b %-d, %Y").to_string(),
    };
    if future {
        format!("in {span}")
    } else {
        format!("{span} ago")
    }
}

/// Truncates `text` to `max_length` UTF-16 units, appending `...` when shortened.
pub fn truncate(text: &str, max_length: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max_length {
        return text.to_string();
    }
    format!("{}...", String::from_utf16_lossy(&units[..max_length]))
}

/// Last path component, splitting on both `\` and `/`.
pub fn get_file_name(full_path: &str) -> &str {
    let name = full_path.rsplit('\\').next().unwrap_or(full_path);
    name.rsplit('/').next().unwrap_or(name)
}

/// Formats audio attributes: `24/96kHz` for lossless, `320 Kbps` / `245 Kbps, VBR` for lossy.
pub fn format_attributes(
    bit_rate: Option<u32>,
    is_variable_bit_rate: Option<bool>,
    bit_depth: Option<u32>,
    sample_rate: Option<u32>,
) -> String {
    let known = |value: Option<u32>| value.filter(|value| *value != 0);
    match (known(bit_depth), known(sample_rate), known(bit_rate)) {
        (Some(depth), Some(rate), _) => format!("{depth}/{}kHz", f64::from(rate) / 1_000.0),
        (.., Some(rate)) if is_variable_bit_rate == Some(true) => format!("{rate} Kbps, VBR"),
        (.., Some(rate)) => format!("{rate} Kbps"),
        _ => String::new(),
    }
}

/// Resolves after `milliseconds`.
pub async fn sleep(milliseconds: u32) {
    gloo_timers::future::TimeoutFuture::new(milliseconds).await;
}

/// JavaScript `encodeURIComponent`.
pub fn encode_uri_component(value: &str) -> String {
    const UNRESERVED: &[u8] = b"-_.!~*'()";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || UNRESERVED.contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Saves `data` as a file named `filename` through a temporary object-URL link.
pub fn download_file(data: &[u8], filename: &str, mime: Option<&str>) -> Result<(), JsValue> {
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("no window"))?;
    let document = window
        .document()
        .ok_or_else(|| JsValue::from_str("no document"))?;

    let blob_constructor: js_sys::Function =
        js_sys::Reflect::get(&window, &JsValue::from_str("Blob"))?.dyn_into()?;
    let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(data));
    let options = js_sys::Object::new();
    js_sys::Reflect::set(
        &options,
        &JsValue::from_str("type"),
        &JsValue::from_str(mime.unwrap_or("application/octet-stream")),
    )?;
    let blob: web_sys::Blob =
        js_sys::Reflect::construct(&blob_constructor, &js_sys::Array::of2(&parts, &options))?
            .dyn_into()?;

    let blob_url = web_sys::Url::create_object_url_with_blob(&blob)?;
    let link = document.create_element("a")?;
    link.set_attribute("style", "display: none")?;
    link.set_attribute("href", &blob_url)?;
    link.set_attribute("download", filename)?;

    let body = document
        .body()
        .ok_or_else(|| JsValue::from_str("no body"))?;
    body.append_with_node_1(&link)?;
    link.unchecked_ref::<web_sys::HtmlElement>().click();
    link.remove();
    web_sys::Url::revoke_object_url(&blob_url)
}

/// Formats a count with thousands separators: `12,345`.
pub fn group_digits(value: impl ToString) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (position, digit) in digits.chars().enumerate() {
        if position > 0 && (digits.len() - position).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// `count` with thousands separators and the noun for it: `1 file`, `1,024 files`.
pub fn plural(count: impl ToString, one: &str, many: &str) -> String {
    let count = count.to_string();
    let noun = if count == "1" { one } else { many };
    format!("{} {noun}", group_digits(count))
}

/// A count in at most four characters for tight spots (tab counts): `9,999`, `22.8k`,
/// `555k`, `1.2M`.
pub fn short_count(value: usize) -> String {
    let n = value as f64;
    match value {
        0..10_000 => group_digits(value),
        10_000..100_000 => format!("{:.1}k", n / 1e3),
        100_000..1_000_000 => format!("{:.0}k", n / 1e3),
        _ => format!("{:.1}M", n / 1e6),
    }
}

/// Detects the peer's path separator from the first path containing one, defaulting to
/// `\` like upstream.
pub fn detect_separator<'a>(paths: impl IntoIterator<Item = &'a str>) -> char {
    paths
        .into_iter()
        .find_map(|path| {
            ['\\', '/']
                .into_iter()
                .find(|&separator| path.contains(separator))
        })
        .unwrap_or('\\')
}

/// The element a listener is on (`event.currentTarget`).
pub fn current_element(event: &web_sys::Event) -> Option<web_sys::Element> {
    event.current_target()?.dyn_into().ok()
}

/// Calls `run` once when `element` is within a screen or so of the viewport. Dropping the
/// result stops watching.
pub fn when_near(element: &web_sys::Element, run: impl Fn() + 'static) -> Option<Near> {
    let callback = wasm_bindgen::closure::Closure::<
        dyn Fn(js_sys::Array, web_sys::IntersectionObserver),
    >::new(
        move |entries: js_sys::Array, observer: web_sys::IntersectionObserver| {
            let near = entries.iter().any(|entry| {
                entry
                    .unchecked_into::<web_sys::IntersectionObserverEntry>()
                    .is_intersecting()
            });
            if near {
                observer.disconnect();
                run();
            }
        },
    );
    let options = web_sys::IntersectionObserverInit::new();
    options.set_root_margin("1000px 0px");
    let observer = web_sys::IntersectionObserver::new_with_options(
        callback.as_ref().unchecked_ref(),
        &options,
    )
    .ok()?;
    observer.observe(element);
    Some(Near {
        observer,
        _callback: callback,
    })
}

/// See [`when_near`].
pub struct Near {
    observer: web_sys::IntersectionObserver,
    _callback: wasm_bindgen::closure::Closure<dyn Fn(js_sys::Array, web_sys::IntersectionObserver)>,
}

impl Drop for Near {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

/// Runs `task` in `owner` rather than the current (possibly short-lived) owner, cancelled
/// when `owner` is disposed.
pub fn spawn_in(
    owner: leptos::prelude::StoredValue<leptos::reactive::owner::WeakOwner>,
    task: impl Future<Output = ()> + 'static,
) {
    use leptos::prelude::WithValue;
    owner.with_value(|owner| {
        if let Some(owner) = owner.upgrade() {
            owner.with(|| leptos::task::spawn_local_scoped_with_cancellation(task));
        }
    });
}

fn session_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.session_storage().ok().flatten()
}

/// The value this tab keeps under `key` in session storage.
pub fn session_item(key: &str) -> Option<String> {
    session_storage()?.get_item(key).ok().flatten()
}

/// Keeps `value` under `key` in this tab's session storage, if available.
pub fn set_session_item(key: &str, value: &str) {
    if let Some(storage) = session_storage() {
        let _ = storage.set_item(key, value);
    }
}

/// Restore once after the list has rendered. Track scrolling in memory and only
/// write on departure, before the next page's scroll events can overwrite it.
pub fn remember_scroll(key: String, ready: leptos::prelude::Signal<bool>) {
    use leptos::prelude::*;
    let saved = session_item(&key)
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or_default();
    let position = StoredValue::new(saved);
    let active = StoredValue::new(false);
    Effect::new(move |_| {
        if ready.get() && !active.get_value() {
            request_animation_frame(move || {
                if active.try_get_value() == Some(false) {
                    if saved > 0.0 {
                        window().scroll_to_with_x_and_y(0.0, saved);
                    }
                    active.set_value(true);
                }
            });
        }
    });
    let scroll = window_event_listener(leptos::ev::scroll, move |_| {
        if active.get_value() {
            position.set_value(window().scroll_y().unwrap_or_default());
        }
    });
    on_cleanup(move || {
        scroll.remove();
        set_session_item(&key, &position.get_value().to_string());
    });
}

/// Remember a list's text filter for this browser tab only.
pub fn session_filter(key: String) -> leptos::prelude::RwSignal<String> {
    use leptos::prelude::{Effect, RwSignal, With};
    let text = RwSignal::new(session_item(&key).unwrap_or_default());
    Effect::new(move |_| {
        text.with(|value| {
            if value.is_empty() {
                if let Some(storage) = session_storage() {
                    let _ = storage.remove_item(&key);
                }
            } else {
                set_session_item(&key, value);
            }
        })
    });
    text
}

/// A value [`stored`] can keep as text.
pub trait Storable: Clone + PartialEq + Send + Sync + 'static {
    fn encode(&self) -> String;
    /// `None` for text this type does not write, e.g. from an older version.
    fn decode(text: &str) -> Option<Self>;
}

impl Storable for bool {
    fn encode(&self) -> String {
        if *self { "1" } else { "0" }.to_owned()
    }

    fn decode(text: &str) -> Option<Self> {
        match text {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        }
    }
}

impl Storable for String {
    fn encode(&self) -> String {
        self.clone()
    }

    fn decode(text: &str) -> Option<Self> {
        Some(text.to_owned())
    }
}

/// Flags, e.g. which chart series are shown: `"10"` for `[true, false]`.
impl<const N: usize> Storable for [bool; N] {
    fn encode(&self) -> String {
        self.iter()
            .map(|set| if *set { '1' } else { '0' })
            .collect()
    }

    fn decode(text: &str) -> Option<Self> {
        let flags: Vec<bool> = text
            .chars()
            .map(|c| bool::decode(&c.to_string()))
            .collect::<Option<_>>()?;
        flags.try_into().ok()
    }
}

/// A view preference kept in this browser's local storage under `key`, so it survives
/// changing pages and reloads. Starts at `default` when nothing (or something this
/// version does not read) is stored, or storage is unavailable; storing the default
/// removes the key.
pub fn stored<T: Storable>(key: &'static str, default: T) -> leptos::prelude::RwSignal<T> {
    use leptos::prelude::{Effect, Get, RwSignal};
    let storage = || web_sys::window()?.local_storage().ok().flatten();
    let value = RwSignal::new(
        storage()
            .and_then(|storage| storage.get_item(key).ok().flatten())
            .and_then(|text| T::decode(&text))
            .unwrap_or_else(|| default.clone()),
    );
    Effect::new(move |_| {
        let current = value.get();
        if let Some(storage) = storage() {
            let _ = if current == default {
                storage.remove_item(key)
            } else {
                storage.set_item(key, &current.encode())
            };
        }
    });
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_time_is_compact_and_switches_to_a_date_after_a_week() {
        let now: Timestamp = "2026-11-30T12:00:00Z".parse().unwrap();
        let ago = |seconds: i64| relative_time(now - jiff::SignedDuration::from_secs(seconds), now);
        assert_eq!(ago(0), "just now");
        assert_eq!(ago(44), "just now");
        assert_eq!(ago(45), "1m ago");
        assert_eq!(ago(5 * 60 + 59), "5m ago");
        assert_eq!(ago(3_599), "59m ago");
        assert_eq!(ago(3_600), "1h ago");
        assert_eq!(ago(86_399), "23h ago");
        assert_eq!(ago(86_400), "1d ago");
        assert_eq!(ago(6 * 86_400 + 86_399), "6d ago");
        // A week or more: the date, in the local zone (UTC in tests).
        assert_eq!(ago(7 * 86_400), "Nov 23, 2026");
        assert_eq!(ago(400 * 86_400), "Oct 26, 2025");
        // Future times, such as a scheduled retry.
        assert_eq!(ago(-1), "in 1s");
        assert_eq!(ago(-30), "in 30s");
        assert_eq!(ago(-90), "in 1m");
        assert_eq!(ago(-2 * 3_600), "in 2h");
        assert_eq!(ago(-3 * 86_400), "in 3d");
        assert_eq!(ago(-8 * 86_400), "Dec 8, 2026");
    }

    #[test]
    fn formats_bytes() {
        assert_eq!(format_bytes_as_unit(1_234_567.0, "MB", 2), "1.18");
        assert_eq!(format_bytes_as_unit(512.0, "B", 2), "512 B");
        assert_eq!(format_bytes_as_unit(1_536.0, "KB", 1), "1.5");
        for (bytes, text) in [
            (0.0, "0 B"),
            (0.5, "0 B"),
            (f64::INFINITY, "0 B"),
            (1.0, "1 B"),
            (1_024.0, "1 KB"),
            (1_234_567.0, "1.18 MB"),
            // Rounds like JavaScript's `toFixed`: ties away from zero, binary values exactly.
            (1.125 * 1_024.0, "1.13 KB"),
            (1.005 * 1_024.0, "1 KB"),
            (9.996 * 1_024.0, "10 KB"),
        ] {
            assert_eq!(format_bytes(bytes), text, "{bytes}");
        }
        assert_eq!(format_bytes_with(1_536.0, 1), "1.5 KB");
    }

    #[test]
    fn formats_seconds() {
        assert_eq!(format_seconds(65.0), "01:05");
        assert_eq!(format_seconds(3_599.0), "59:59");
        assert_eq!(format_seconds(3_661.0), "01:01:01");
    }

    #[test]
    fn formats_speed() {
        assert_eq!(format_speed(0.0), "0 B/s");
        assert_eq!(format_speed(1_536.0), "1.5 KB/s");
        assert_eq!(format_speed(0.5), "0 B/s");
        assert_eq!(format_speed(f64::NAN), "0 B/s");
    }

    #[test]
    fn pluralises() {
        assert_eq!(plural(1usize, "file", "files"), "1 file");
        assert_eq!(plural(0u64, "file", "files"), "0 files");
        assert_eq!(plural(1_024usize, "file", "files"), "1,024 files");
    }

    #[test]
    fn groups_digits() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1000), "1,000");
        assert_eq!(group_digits(12_345_678u64), "12,345,678");
    }

    #[test]
    fn truncates_text() {
        assert_eq!(truncate("", 3), "");
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcdef", 3), "abc...");
    }

    #[test]
    fn splits_paths() {
        assert_eq!(get_file_name("@@a\\b\\c.mp3"), "c.mp3");
        assert_eq!(get_file_name("a/b/c.mp3"), "c.mp3");
    }

    #[test]
    fn formats_attributes() {
        assert_eq!(
            format_attributes(Some(1411), None, Some(24), Some(96_000)),
            "24/96kHz"
        );
        assert_eq!(
            format_attributes(None, None, Some(16), Some(44_100)),
            "16/44.1kHz"
        );
        assert_eq!(
            format_attributes(Some(245), Some(true), None, None),
            "245 Kbps, VBR"
        );
        assert_eq!(
            format_attributes(Some(320), Some(false), None, None),
            "320 Kbps"
        );
        assert_eq!(format_attributes(None, None, None, None), "");
    }

    #[test]
    fn short_counts() {
        assert_eq!(super::short_count(9_999), "9,999");
        assert_eq!(super::short_count(22_811), "22.8k");
        assert_eq!(super::short_count(555_133), "555k");
        assert_eq!(super::short_count(1_234_567), "1.2M");
    }

    #[test]
    fn encodes_paths() {
        assert_eq!(encode_uri_component("a b/ü"), "a%20b%2F%C3%BC");
    }
}
