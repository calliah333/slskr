//! `docs/API.md` lists every enum's JSON values and every live event topic for script
//! authors. These tests keep those tables equal to what the types serialize. The
//! `variants!` match is exhaustive, so adding a variant does not compile until it is listed
//! here, and then the test fails until the table lists it too.

use std::collections::BTreeSet;

use serde::Serialize;
use slskr_types::{
    config::ApiKeyRole,
    conversations::MessageDirection,
    events::EventType,
    realtime::Topic,
    search::SearchState,
    server::ConnectionState,
    setup::LoginTestFailure,
    transfers::{TransferDirection, TransferState},
    users::UserPresence,
};

const API_MD: &str = include_str!("../../../docs/API.md");

/// Every variant of a fieldless enum, checked for exhaustiveness by the compiler.
macro_rules! variants {
    ($ty:ident: $($variant:ident),+ $(,)?) => {{
        let _exhaustive = |value: $ty| match value { $($ty::$variant)|+ => () };
        vec![$($ty::$variant),+]
    }};
}

fn json_values<T: Serialize>(values: Vec<T>) -> BTreeSet<String> {
    values
        .iter()
        .map(|value| match serde_json::to_value(value).unwrap() {
            serde_json::Value::String(s) => s,
            other => panic!("not a string enum: {other}"),
        })
        .collect()
}

/// The backticked words in `cell`.
fn ticked(cell: &str) -> BTreeSet<String> {
    cell.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// The values the `## Enums` table lists for `name`.
fn documented_enum(name: &str) -> BTreeSet<String> {
    let prefix = format!("| `{name}` |");
    let row = API_MD
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("docs/API.md has no Enums row for {name}"));
    ticked(&row[prefix.len()..])
}

#[test]
fn enum_table_matches_types() {
    let cases = [
        (
            "TransferState",
            json_values(
                variants!(TransferState: Requested, QueuedLocally, QueuedRemotely,
                Initializing, InProgress, Succeeded, Cancelled, TimedOut, Errored, Rejected,
                Aborted),
            ),
        ),
        (
            "SearchState",
            json_values(
                variants!(SearchState: Requested, Queued, InProgress, Completed,
                TimedOut, Cancelled, ResponseLimitReached, FileLimitReached, Errored),
            ),
        ),
        (
            "ConnectionState",
            json_values(
                variants!(ConnectionState: Disconnected, Connecting, Connected,
                LoggingIn, LoggedIn, Disconnecting),
            ),
        ),
        (
            "TransferDirection",
            json_values(variants!(TransferDirection: Download, Upload)),
        ),
        (
            "UserPresence",
            json_values(variants!(UserPresence: Offline, Away, Online)),
        ),
        (
            "MessageDirection",
            json_values(variants!(MessageDirection: In, Out)),
        ),
        (
            "EventType",
            json_values(
                variants!(EventType: DownloadFileComplete, DownloadDirectoryComplete,
                UploadFileComplete, PrivateMessageReceived, RoomMessageReceived,
                ServerConnected, ServerDisconnected),
            ),
        ),
        (
            "Role",
            json_values(variants!(ApiKeyRole: ReadOnly, ReadWrite, Admin)),
        ),
        (
            "LoginTestFailure",
            json_values(
                variants!(LoginTestFailure: InvalidPassword, InvalidUsername,
                ServerFull, ServerPrivate, InvalidVersion, Rejected, Unreachable, Timeout,
                Error),
            ),
        ),
    ];
    for (name, serialized) in cases {
        assert_eq!(
            documented_enum(name),
            serialized,
            "docs/API.md Enums row {name}"
        );
    }
}

#[test]
fn live_event_topics_match_types() {
    let section = API_MD
        .split("## Live events")
        .nth(1)
        .expect("docs/API.md has a Live events section");
    let documented: BTreeSet<String> = section
        .lines()
        .take_while(|line| !line.starts_with("## "))
        .filter(|line| line.starts_with("| `"))
        .filter_map(|line| ticked(line.split('|').nth(1)?).into_iter().next())
        .collect();
    let topics = json_values(variants!(Topic: State, Settings, Searches, Logs, Metrics,
        Transfers, Conversations, Rooms));
    assert_eq!(documented, topics, "docs/API.md Live events topics");
}
