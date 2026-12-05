//! Runtime configuration: the `web.url_base` the daemon injects into `index.html`.

use std::cell::OnceCell;

thread_local! {
    static URL_BASE: OnceCell<String> = const { OnceCell::new() };
}

/// Reads `window.urlBase` (injected by the daemon into index.html) without a trailing `/`,
/// so `"/"` and missing values map to `""`.
fn read_url_base() -> String {
    let Some(window) = web_sys::window() else {
        return String::new();
    };
    js_sys::Reflect::get(&window, &"urlBase".into())
        .ok()
        .and_then(|value| value.as_string())
        .map(|base| base.trim_end_matches('/').to_owned())
        .unwrap_or_default()
}

/// The URL base the UI is served under (e.g. `""` or `"/slskr"`).
pub fn url_base() -> String {
    URL_BASE.with(|cell| cell.get_or_init(read_url_base).clone())
}

/// Base URL of the HTTP API (`{url_base}/api`).
pub fn api_base_url() -> String {
    format!("{}/api", url_base())
}

/// Path of the live updates WebSocket (`{url_base}/api/events`).
pub fn events_path() -> String {
    format!("{}{}", url_base(), slskr_types::realtime::PATH)
}
