//! Time formatting for the System tabs, in the browser's time zone.

use jiff::Timestamp;

use crate::services::util::local;

/// The full local date and time, for `title` attributes: `2026-11-23 14:05:09 (UTC+01:00)`.
pub fn full(time: Timestamp) -> String {
    local(time)
        .strftime("%Y-%m-%d %H:%M:%S (UTC%:z)")
        .to_string()
}

/// The local time of day with milliseconds: `14:05:09.123`.
pub fn clock(time: Timestamp) -> String {
    local(time).strftime("%H:%M:%S%.3f").to_string()
}
