//! Downloads and uploads (`/downloads`, `/uploads`).
//!
//! The list is fetched on load, on reconnect and every 30 s (every second while live
//! updates are unavailable); the `transfers` topic applies changes in between
//! (`live::LiveList`). Rendering stays cheap with thousands of transfers: each transfer
//! lives in its own signal (`Page::rows`) that is only written when that transfer changed,
//! so a progress tick re-renders one row. The grouped and filtered
//! layout (`Page::layout`) is a memo over a slim index (id, user, path, size, state) that
//! changes only when a transfer is added, removed or changes state; the keyed `For`
//! lists below it keep existing rows in place.

mod groups;
mod live;
mod search;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use gloo_net::http::Method;
use jiff::Timestamp;
use leptos::{prelude::*, task::spawn_local_scoped_with_cancellation};
use slskr_types::shares::Share;
use slskr_types::transfer_query::{Searchable, TransferQuery};
use slskr_types::transfers::{
    CompletedFilter, DownloadFile, EnqueueDownloads, EnqueueDownloadsRequest, EnqueuedDownloads,
    Transfer, TransferDirection, TransferListSummary, TransferState as State,
};

use crate::{
    components::query_fields::QueryFields,
    config,
    services::{
        api,
        events::{Event, Status as EventsStatus, Topic, use_events},
        util::{self, spawn_in},
    },
    ui::{
        Alert, Badge, Button, DropdownMenu, EmptyState, Icon, Loading, Modal, ModalAction, Pager,
        Stat,
    },
};

/// Local storage key: whether transfer folders start collapsed (downloads and uploads).
const COLLAPSED_KEY: &str = "slskr-transfer-folders-collapsed";
/// Local storage key: whether transfer lists use compact rows (downloads and uploads).
const COMPACT_KEY: &str = "slskr-transfers-compact";

/// Where a transfer is in its life, for counts and the state filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Category {
    Active,
    Queued,
    /// Queued until a set time: a failed download waiting to be retried, or an upload to
    /// a user held after repeated failures.
    Retrying,
    Succeeded,
    Failed,
    Cancelled,
}

impl Category {
    fn of(state: State) -> Self {
        match state {
            State::Requested | State::Initializing | State::InProgress => Self::Active,
            State::QueuedLocally | State::QueuedRemotely => Self::Queued,
            State::Succeeded => Self::Succeeded,
            State::Cancelled => Self::Cancelled,
            State::TimedOut | State::Errored | State::Rejected | State::Aborted => Self::Failed,
        }
    }
}

/// The state filter (segmented control).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filter {
    All,
    Active,
    Queued,
    Retrying,
    Completed,
    Failed,
}

/// Stored by its label: each list remembers its filter.
impl util::Storable for Filter {
    fn encode(&self) -> String {
        self.label().to_owned()
    }

    fn decode(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|filter| filter.label() == text)
    }
}

impl Filter {
    const ALL: [Self; 6] = [
        Self::All,
        Self::Active,
        Self::Queued,
        Self::Retrying,
        Self::Completed,
        Self::Failed,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Active",
            Self::Queued => "Queued",
            Self::Retrying => "Retrying",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
        }
    }

    fn display_label(self, is_download: bool) -> &'static str {
        if !is_download && self == Self::Retrying {
            "On hold"
        } else {
            self.label()
        }
    }

    /// Which completed transfers the daemon pages through for this filter. Active and
    /// Queued load the newest page of all of them, so the files their users just
    /// finished stay listed next to the rest.
    fn completed(self) -> CompletedFilter {
        match self {
            Self::All | Self::Active | Self::Queued | Self::Retrying => CompletedFilter::All,
            Self::Completed => CompletedFilter::Succeeded,
            Self::Failed => CompletedFilter::Failed,
        }
    }

    /// The files the filter's tab counts.
    fn count(self, counts: &Counts) -> usize {
        match self {
            Self::All => counts.files,
            Self::Active => counts.active,
            Self::Queued => counts.queued,
            Self::Retrying => counts.retrying,
            Self::Completed => counts.succeeded,
            Self::Failed => counts.failed + counts.cancelled,
        }
    }

    fn matches(self, category: Category) -> bool {
        match self {
            Self::All => true,
            Self::Active => category == Category::Active,
            Self::Queued => category == Category::Queued,
            Self::Retrying => category == Category::Retrying,
            Self::Completed => category == Category::Succeeded,
            Self::Failed => matches!(category, Category::Failed | Category::Cancelled),
        }
    }

    /// Whether the filter picks users rather than files: a user with a matching file is
    /// listed with all of their loaded files, so an album being transferred keeps its
    /// shape instead of each file appearing when it starts and leaving when it ends.
    fn by_user(self) -> bool {
        matches!(self, Self::Active | Self::Queued | Self::Retrying)
    }
}

/// The slim, rarely changing part of a transfer: what grouping, filtering, counts and
/// bulk actions need. Progress fields stay out so a progress tick leaves it unchanged.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    id: String,
    username: String,
    filename: String,
    root: Option<String>,
    size: u64,
    state: State,
    /// When a queued transfer is next tried, if it waits for a set time.
    retry_at: Option<Timestamp>,
    requested_at: Timestamp,
    ended_at: Option<Timestamp>,
    error: Option<String>,
    /// What the search looks at.
    searchable: Searchable,
}

impl Entry {
    fn new(file: &Transfer) -> Self {
        Self {
            id: file.id.clone(),
            username: file.username.clone(),
            filename: file.filename.clone(),
            root: file.root.clone(),
            size: file.size,
            state: file.state,
            retry_at: file.next_attempt_at,
            requested_at: file.requested_at,
            ended_at: file.ended_at,
            error: file.error.clone(),
            searchable: Searchable::new(file),
        }
    }

    fn category(&self) -> Category {
        match Category::of(self.state) {
            Category::Queued if self.retry_at.is_some() => Category::Retrying,
            category => category,
        }
    }

    fn matches(&self, file: &Transfer) -> bool {
        self.id == file.id
            && self.username == file.username
            && self.filename == file.filename
            && self.root == file.root
            && self.size == file.size
            && self.state == file.state
            && self.requested_at == file.requested_at
            && self.retry_at == file.next_attempt_at
            && self.ended_at == file.ended_at
            && self.error == file.error
    }
}

/// The page's counts: active transfers from the loaded rows (every one is loaded, and kept
/// current by events), completed ones from the daemon's summary of the whole list. Before
/// the summary arrives, the loaded rows alone.
fn count(index: &[Entry], summary: Option<&TransferListSummary>) -> Counts {
    let mut counts = Counts::default();
    for entry in index
        .iter()
        .filter(|entry| summary.is_none() || !entry.state.is_complete())
    {
        counts.add(entry);
    }
    for state in summary.into_iter().flat_map(|summary| &summary.states) {
        if !state.state.is_complete() {
            continue;
        }
        let files = usize::try_from(state.files).unwrap_or(usize::MAX);
        counts.files = counts.files.saturating_add(files);
        counts.bytes = counts.bytes.saturating_add(state.bytes);
        match Category::of(state.state) {
            Category::Succeeded => counts.succeeded += files,
            Category::Cancelled => counts.cancelled += files,
            _ => counts.failed += files,
        }
    }
    counts
}

/// Transfer counts by category.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    files: usize,
    bytes: u64,
    active: usize,
    queued: usize,
    retrying: usize,
    succeeded: usize,
    failed: usize,
    cancelled: usize,
}

impl Counts {
    fn merge(&mut self, other: &Self) {
        self.files += other.files;
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.active += other.active;
        self.queued += other.queued;
        self.retrying += other.retrying;
        self.succeeded += other.succeeded;
        self.failed += other.failed;
        self.cancelled += other.cancelled;
    }

    fn add(&mut self, entry: &Entry) {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(entry.size);
        match entry.category() {
            Category::Active => self.active += 1,
            Category::Queued => self.queued += 1,
            Category::Retrying => self.retrying += 1,
            Category::Succeeded => self.succeeded += 1,
            Category::Failed => self.failed += 1,
            Category::Cancelled => self.cancelled += 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct DirLayout {
    directory: String,
    files: Vec<String>,
    counts: Counts,
}

/// One user's visible transfers, grouped by remote directory.
#[derive(Clone, Debug, PartialEq)]
struct UserLayout {
    username: String,
    directories: Vec<DirLayout>,
    counts: Counts,
    /// The single sending file for an upload peer. Progress stays in its row signal.
    sending: Option<String>,
    oldest_queued: Option<Timestamp>,
    /// The earliest time a listed file waits for (see [`Category::Retrying`]).
    retry_at: Option<Timestamp>,
    /// The error of the listed file that failed last.
    last_error: Option<(Timestamp, String)>,
}

/// Groups the entries matching the state filter and the search `text` by user, then
/// by remote directory, in first-seen order; files are sorted by name within a directory.
fn build_layout(index: &[Entry], filter: Filter, text: &str) -> Vec<UserLayout> {
    let query = TransferQuery::parse(text);
    let now = Timestamp::now();
    let mut users = Vec::<UserLayout>::new();
    let mut user_positions = HashMap::<&str, usize>::new();
    let mut dir_positions = HashMap::<(usize, &str), usize>::new();
    let mut names = HashMap::<&str, &str>::new();
    let picked = filter.by_user().then(|| {
        index
            .iter()
            .filter(|entry| filter.matches(entry.category()))
            .map(|entry| entry.username.as_str())
            .collect::<HashSet<_>>()
    });
    for entry in index {
        let shown = match &picked {
            Some(users) => users.contains(entry.username.as_str()),
            None => filter.matches(entry.category()),
        };
        if !shown || !query.matches(&entry.searchable, now) {
            continue;
        }
        let user = *user_positions
            .entry(entry.username.as_str())
            .or_insert_with(|| {
                users.push(UserLayout {
                    username: entry.username.clone(),
                    directories: Vec::new(),
                    counts: Counts::default(),
                    sending: None,
                    oldest_queued: None,
                    retry_at: None,
                    last_error: None,
                });
                users.len() - 1
            });
        let directory = util::directory_of(&entry.filename);
        let layout = &mut users[user];
        layout.counts.add(entry);
        if entry.state == State::InProgress {
            layout.sending = Some(entry.id.clone());
        }
        if entry.category() == Category::Queued {
            layout.oldest_queued = Some(
                layout
                    .oldest_queued
                    .map_or(entry.requested_at, |at| at.min(entry.requested_at)),
            );
        }
        if entry.category() == Category::Retrying {
            layout.retry_at = layout.retry_at.min(entry.retry_at).or(entry.retry_at);
        }
        if let (Some(ended), Some(error)) = (entry.ended_at, &entry.error)
            && entry.category() == Category::Failed
            && layout
                .last_error
                .as_ref()
                .is_none_or(|(last, _)| *last < ended)
        {
            layout.last_error = Some((ended, error.clone()));
        }
        let position = *dir_positions.entry((user, directory)).or_insert_with(|| {
            layout.directories.push(DirLayout {
                directory: directory.to_owned(),
                files: Vec::new(),
                counts: Counts::default(),
            });
            layout.directories.len() - 1
        });
        layout.directories[position].counts.add(entry);
        names.insert(&entry.id, util::get_file_name(&entry.filename));
        layout.directories[position].files.push(entry.id.clone());
    }
    for user in &mut users {
        for directory in &mut user.directories {
            directory.files.sort_unstable_by(|a, b| {
                names[a.as_str()]
                    .cmp(names[b.as_str()])
                    .then_with(|| a.cmp(b))
            });
        }
    }
    users
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Retry,
    Cancel,
    Remove,
}

impl Operation {
    fn allows(self, direction: TransferDirection, state: State) -> bool {
        match self {
            Self::Retry => direction == TransferDirection::Download && state.is_failed(),
            Self::Cancel => !state.is_complete(),
            Self::Remove => state.is_complete(),
        }
    }
}

type Change = Callback<(Operation, Vec<Entry>)>;

/// Everything the group, directory and row components share. `Copy`, so it is passed by
/// value instead of a dozen props.
#[derive(Clone, Copy)]
struct Page {
    direction: TransferDirection,
    /// One signal per transfer, written only when that transfer changed.
    rows: StoredValue<HashMap<String, ArcRwSignal<Transfer>>>,
    index: RwSignal<Vec<Entry>>,
    layout: Memo<Vec<UserLayout>>,
    selected: RwSignal<HashSet<String>>,
    busy: Signal<bool>,
    connected: Signal<bool>,
    change: Change,
    /// The transfer shown in the details dialog.
    details: RwSignal<Option<String>>,
    /// Refreshed every 30 s for relative times ("2h ago").
    now: RwSignal<Timestamp>,
    /// Whether folders start collapsed (remembered; a folder's own toggle overrides it).
    collapse: RwSignal<bool>,
    /// Uploads: the name peers see for the one shared folder, when there is only one.
    /// Folder rows leave it out, since every upload is in it.
    share_root: RwSignal<Option<String>>,
}

impl Page {
    /// Entries of the given ids (in index order).
    fn entries(self, ids: &HashSet<String>) -> Vec<Entry> {
        self.index.with_untracked(|index| {
            index
                .iter()
                .filter(|entry| ids.contains(&entry.id))
                .cloned()
                .collect()
        })
    }

    /// Entries of one user (or all users) that the operation applies to and that match
    /// `keep`.
    fn targets(
        self,
        operation: Operation,
        username: Option<&str>,
        keep: impl Fn(&Entry) -> bool,
    ) -> Vec<Entry> {
        let shown = (operation == Operation::Remove).then(|| {
            self.layout.with_untracked(|users| {
                users
                    .iter()
                    .flat_map(|user| &user.directories)
                    .flat_map(|dir| &dir.files)
                    .cloned()
                    .collect::<HashSet<_>>()
            })
        });
        self.index.with_untracked(|index| {
            index
                .iter()
                .filter(|entry| shown.as_ref().is_none_or(|ids| ids.contains(&entry.id)))
                .filter(|entry| username.is_none_or(|name| entry.username == name))
                .filter(|entry| operation.allows(self.direction, entry.state) && keep(entry))
                .cloned()
                .collect()
        })
    }
}

fn collection(direction: TransferDirection) -> String {
    format!("/transfers/{}", direction.collection())
}

fn transfer_url(direction: TransferDirection, id: &str) -> String {
    format!(
        "{}/{}",
        collection(direction),
        util::encode_uri_component(id)
    )
}

#[component]
pub fn Transfers(direction: TransferDirection) -> impl IntoView {
    let connected = super::app::use_connected();
    let rows = StoredValue::new(HashMap::<String, ArcRwSignal<Transfer>>::new());
    let index = RwSignal::new(Vec::<Entry>::new());
    let speed = RwSignal::new(0.0_f64);
    let loading = RwSignal::new(true);
    let load_error = RwSignal::new(None::<String>);
    let action_error = RwSignal::new(None::<String>);
    let working = RwSignal::new(None::<Operation>);
    let selected = RwSignal::new(HashSet::<String>::new());
    let details = RwSignal::new(None::<String>);
    let now = RwSignal::new(Timestamp::now());
    let filter = util::stored(
        if direction == TransferDirection::Download {
            "slskr-downloads-filter"
        } else {
            "slskr-uploads-filter"
        },
        Filter::All,
    );
    crate::ui::form::use_search_shortcut(".transfers-toolbar input[type=search]");
    let query = util::session_filter(format!("slskr.{}-query", direction.collection()));
    let confirm_clear = RwSignal::new(false);
    let confirm_cancel = RwSignal::new(false);
    let is_download = direction == TransferDirection::Download;
    let noun = if is_download { "download" } else { "upload" };

    // The search applies to the loaded rows at once, and to the daemon's list (so
    // that pages hold only matches) once typing pauses.
    let server_query = RwSignal::new(query.with_untracked(|q| q.trim().to_lowercase()));
    let query_edits = StoredValue::new(0_u64);
    Effect::new(move |_| {
        let text = query.get().trim().to_lowercase();
        let edit = query_edits.get_value().wrapping_add(1);
        query_edits.set_value(edit);
        spawn_local_scoped_with_cancellation(async move {
            util::sleep(300).await;
            if query_edits.try_get_value() == Some(edit) && server_query.get_untracked() != text {
                server_query.set(text);
            }
        });
    });
    // The daemon's counts of the whole list; the loaded rows are one page of it.
    let summary = RwSignal::new(None::<TransferListSummary>);

    let layout = Memo::new(move |_| {
        index.with(|index| query.with(|query| build_layout(index, filter.get(), query)))
    });
    let counts = Memo::new(move |_| {
        index.with(|index| summary.with(|summary| count(index, summary.as_ref())))
    });

    // Selection follows what is visible: rows hidden by a filter (or gone) drop out.
    Effect::new(move |_| {
        layout.with(|layout| {
            let visible = layout
                .iter()
                .flat_map(|user| &user.directories)
                .flat_map(|directory| &directory.files)
                .map(String::as_str)
                .collect::<HashSet<_>>();
            if selected
                .with_untracked(|selected| selected.iter().any(|id| !visible.contains(id.as_str())))
            {
                selected.update(|selected| selected.retain(|id| visible.contains(id.as_str())));
            }
        });
    });

    // Every active transfer is listed, and one page of the completed ones (newest first):
    // retention keeps completed transfers forever by default.
    const PAGE: u32 = 200;
    let page_key = format!("slskr.{}-page", direction.collection());
    let page_index = RwSignal::new(
        util::session_item(&page_key)
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or_default(),
    );
    Effect::new(move |_| util::set_session_item(&page_key, &page_index.get().to_string()));
    util::remember_scroll(
        format!("slskr.{}-scroll", direction.collection()),
        Signal::derive(move || !loading.get() && load_error.with(Option::is_none)),
    );
    let pages = Signal::derive(move || {
        let completed = counts.with(|c| match filter.get() {
            Filter::All => c.succeeded + c.failed + c.cancelled,
            Filter::Active | Filter::Queued | Filter::Retrying => 0,
            other => other.count(c),
        });
        u32::try_from(completed)
            .unwrap_or(u32::MAX)
            .div_ceil(PAGE)
            .max(1)
    });
    Effect::new(move |_| {
        if summary.with(Option::is_some) && page_index.get() >= pages.get() {
            page_index.set(pages.get() - 1);
        }
    });
    // Another view starts at its first page.
    Effect::new(move |previous: Option<()>| {
        filter.track();
        server_query.track();
        if previous.is_some() {
            page_index.set(0);
        }
    });

    // Requests run in the page's owner, not the clicked control's: a menu can unmount while
    // they are still running.
    let owner = StoredValue::new(Owner::current().expect("the page has an owner").downgrade());

    // A hidden page keeps the list but renders it when shown.
    let live = StoredValue::new(live::LiveList::new(direction));
    let stale = StoredValue::new(false);
    let render = move || {
        if document().hidden() {
            stale.set_value(true);
        } else {
            stale.set_value(false);
            live.with_value(|live| apply_snapshot(live.list(), rows, index, speed));
        }
    };
    let text_param = move || {
        let text = server_query.get_untracked();
        if text.is_empty() {
            String::new()
        } else {
            format!("&query={}", util::encode_uri_component(&text))
        }
    };
    // The summary follows the list: with each fetch, and soon after transfers complete.
    let summaries = StoredValue::new(0_u64);
    let summary_due = StoredValue::new(false);
    let summary_answered = StoredValue::new(0_u64);
    let fetch_summary = move || {
        summary_due.set_value(false);
        let ticket = summaries.get_value().wrapping_add(1);
        summaries.set_value(ticket);
        let url = format!(
            "{}/summary?include_removed=false{}",
            collection(direction),
            text_param()
        );
        spawn_in(owner, async move {
            let result = api::get::<TransferListSummary>(&url).await;
            if summaries.try_get_value() != Some(ticket) {
                return;
            }
            summary_answered.set_value(ticket);
            if let Ok(result) = result
                && summary.with_untracked(|current| current.as_ref() != Some(&result))
            {
                summary.set(Some(result));
            }
        });
    };
    let validator = StoredValue::new(None::<(String, String)>);
    let fetches = StoredValue::new(0_u64);
    // Events may have been missed since the running fetch started.
    let refetch_due = StoredValue::new(false);
    let fetch = move || {
        refetch_due.set_value(false);
        let ticket = fetches.get_value().wrapping_add(1);
        fetches.set_value(ticket);
        let page = page_index.get_untracked();
        let url = format!(
            "{}?include_removed=false&recent_completed={PAGE}&completed_offset={}&completed={}{}",
            collection(direction),
            page.saturating_mul(PAGE),
            filter.get_untracked().completed().as_str(),
            text_param()
        );
        let etag = validator.with_value(|validator| {
            validator
                .as_ref()
                .filter(|(path, _)| *path == url)
                .map(|(_, etag)| etag.clone())
        });
        live.update_value(|live| {
            live.begin_fetch(
                page == 0,
                server_query.with_untracked(|text| TransferQuery::parse(text)),
            );
        });
        fetch_summary();
        spawn_in(owner, async move {
            let snapshot = api::get_if_changed::<Vec<Transfer>>(&url, etag.as_deref()).await;
            // A newer fetch (or a view change) supersedes this one.
            if fetches.try_get_value() != Some(ticket) {
                return;
            }
            let message = match snapshot {
                Ok(Some((list, etag))) => {
                    live.update_value(|live| live.finish_fetch(list));
                    render();
                    validator.set_value(etag.map(|etag| (url, etag)));
                    None
                }
                Ok(None) => {
                    live.update_value(live::LiveList::end_fetch);
                    None
                }
                Err(error) => {
                    live.update_value(live::LiveList::end_fetch);
                    Some(error.to_string())
                }
            };
            if load_error.with_untracked(|previous| *previous != message) {
                load_error.set(message);
            }
            if loading.get_untracked() {
                loading.set(false);
            }
        });
    };
    // A new page starts at the top.
    Effect::new(move |previous: Option<u32>| {
        let page = page_index.get();
        if previous.is_some_and(|previous| previous != page) {
            window().scroll_to_with_x_and_y(0.0, 0.0);
        }
        page
    });
    // The first load, and again when the view changes.
    Effect::new(move |_| {
        page_index.track();
        filter.track();
        server_query.track();
        fetch();
    });
    let events = use_events();
    events.on(Topic::Transfers, move |event| match event {
        // (Re)subscribed: possibly after missed events, so fetch again too.
        Event::TransferList(files) => {
            live.update_value(|live| live.update(files));
            render();
            if live.with_value(live::LiveList::is_fetching) {
                refetch_due.set_value(true);
            } else {
                fetch();
            }
        }
        Event::TransferUpdated(files) => {
            live.update_value(|live| live.update(files));
            render();
            // A transfer of this list completed (or was added): its counts changed.
            if files.iter().any(|file| {
                file.direction == direction && (file.state.is_complete() || file.removed)
            }) {
                summary_due.set_value(true);
            }
        }
        Event::TransferRemoved { ids } => {
            live.update_value(|live| live.remove(ids));
            render();
            summary_due.set_value(true);
        }
        _ => {}
    });
    let socket = events.status();
    // A scoped future would keep the page owner alive for the entire polling loop.
    leptos::task::spawn_local(async move {
        let mut ticks = 0_u32;
        let mut since_fetch = 0_u32;
        loop {
            util::sleep(1_000).await;
            if stale.try_get_value().is_none() {
                break;
            }
            if document().hidden() {
                continue;
            }
            ticks = ticks.wrapping_add(1);
            since_fetch += 1;
            if ticks.is_multiple_of(30) {
                now.set(Timestamp::now());
            }
            if stale.get_value() {
                render();
            }
            // Completions come in bursts; count them at most every 3 s.
            if summary_due.get_value() && ticks.is_multiple_of(3) {
                fetch_summary();
            }
            // Without live updates, poll every second as a fallback, but let a slow answer
            // arrive: a new request supersedes the running one.
            let idle = !live.with_value(live::LiveList::is_fetching)
                && summary_answered.get_value() == summaries.get_value();
            let due = refetch_due.get_value() || socket.get_untracked() != EventsStatus::Open;
            if since_fetch >= 30 || (due && idle) {
                since_fetch = 0;
                fetch();
            }
        }
    });

    let change = Callback::new(move |(operation, files): (Operation, Vec<Entry>)| {
        if working.with_untracked(Option::is_some)
            || (operation == Operation::Retry && !connected.get_untracked())
        {
            return;
        }
        let files = files
            .into_iter()
            .filter(|file| operation.allows(direction, file.state))
            .collect::<Vec<_>>();
        if files.is_empty() {
            return;
        }
        working.set(Some(operation));
        action_error.set(None);
        // Unscoped: leaving the page must not stop the rest of the requests.
        leptos::task::spawn_local(async move {
            let errors = match operation {
                Operation::Retry => retry(files).await,
                Operation::Cancel | Operation::Remove => {
                    change_transfers(direction, operation, files).await
                }
            };
            if !errors.is_empty() {
                let message = errors.into_iter().collect::<Vec<_>>().join("; ");
                let _ = action_error.try_set(Some(message));
            }
            let _ = working.try_set(None);
        });
    });

    let busy = Signal::derive(move || working.with(Option::is_some));
    let page = Page {
        direction,
        rows,
        index,
        layout,
        selected,
        busy,
        connected,
        change,
        details,
        now,
        collapse: util::stored(COLLAPSED_KEY, false),
        share_root: RwSignal::new(None),
    };
    if !is_download {
        spawn_local_scoped_with_cancellation(async move {
            if let Ok(shares) = api::get::<Vec<Share>>("/shares").await {
                page.share_root.set(single_share_root(&shares));
            }
        });
    }

    let clear_completed = move || {
        if working.with_untracked(Option::is_some) {
            return;
        }
        working.set(Some(Operation::Remove));
        action_error.set(None);
        spawn_in(owner, async move {
            let url = format!("{}/completed", collection(direction));
            if let Err(error) = api::request_text(Method::DELETE, &url, None).await {
                action_error.set(Some(error.to_string()));
            }
            working.set(None);
        });
    };

    let compact = util::stored(COMPACT_KEY, false);
    let fields_open = util::stored(search::OPEN_KEY, false);
    // Retrying acts on the loaded rows.
    let is_failed = |entry: &Entry| entry.category() == Category::Failed;
    let has_failed = Memo::new(move |_| index.with(|index| index.iter().any(is_failed)));
    let has_open = Signal::derive(move || counts.with(|c| c.active + c.queued + c.retrying > 0));
    let has_completed =
        Signal::derive(move || counts.with(|c| c.succeeded + c.failed + c.cancelled > 0));
    let shown = Memo::new(move |_| {
        layout.with(|users| {
            let mut counts = Counts::default();
            for user in users {
                counts.merge(&user.counts);
            }
            counts
        })
    });
    let header_actions = move || {
        view! {
            {is_download.then(|| view! {
                <Button icon="rotate-cw" text="Retry failed"
                    disabled=Signal::derive(move || busy.get() || !connected.get() || !has_failed.get())
                    loading=Signal::derive(move || working.get() == Some(Operation::Retry))
                    on_click=Callback::new(move |_| change.run((Operation::Retry,
                        page.targets(Operation::Retry, None, is_failed))))/>
            })}
            <Button variant="danger-outline" icon="circle-x" text="Cancel all"
                disabled=Signal::derive(move || busy.get() || !has_open.get())
                loading=Signal::derive(move || working.get() == Some(Operation::Cancel))
                on_click=Callback::new(move |_| confirm_cancel.set(true))/>
            <DropdownMenu label="Clear finished transfers" text=Signal::stored("Clear".to_owned()) icon="trash-2">
                <button type="button" class="menu__item" role="menuitem"
                    disabled=move || busy.get() || shown.with(|c| c.succeeded == 0)
                    on:click=move |_| change.run((Operation::Remove,
                        page.targets(Operation::Remove, None, |entry| entry.state == State::Succeeded)))>
                    <Icon name="circle-check"/>"Clear shown succeeded"
                </button>
                <button type="button" class="menu__item" role="menuitem"
                    disabled=move || busy.get() || shown.with(|c| c.failed + c.cancelled == 0)
                    on:click=move |_| change.run((Operation::Remove,
                        page.targets(Operation::Remove, None, |entry| entry.state.is_failed())))>
                    <Icon name="circle-alert"/>"Clear shown failed and cancelled"
                </button>
                <div class="menu__separator"></div>
                <button type="button" class="menu__item" role="menuitem"
                    disabled=move || busy.get() || !has_completed.get()
                    on:click=move |_| confirm_clear.set(true)>
                    <Icon name="trash-2"/>"Clear all completed"
                </button>
            </DropdownMenu>
        }
    };

    let title = if is_download { "Downloads" } else { "Uploads" };
    let empty = Signal::derive(move || index.with(Vec::is_empty));
    let filtering =
        Signal::derive(move || filter.get() != Filter::All || query.with(|q| !q.trim().is_empty()));
    let no_matches = Signal::derive(move || layout.with(Vec::is_empty));
    let base = config::url_base();
    let (empty_title, empty_href, empty_icon, empty_action) = if is_download {
        (
            "No downloads yet",
            format!("{base}/searches"),
            "search",
            "Go to Search",
        )
    } else {
        (
            "No uploads yet",
            format!("{base}/system/shares"),
            "share-2",
            "Manage shares",
        )
    };

    view! {
        <div class="transfers stack" class:transfers--busy=busy class:transfers--compact=compact>
            {(!is_download).then(|| view! { <UploadStats/> })}
            <div class="page-header transfers-header">
                <div class="stack stack--sm">
                    <h1 class="sr-only">{title}</h1>
                    <div class="cluster transfers-summary" aria-live="polite">
                        {move || counts.with(|c| summary_badges(*c, if is_download { speed.get() } else { 0.0 }))}
                    </div>
                </div>
                <Show when=move || !empty.get()><div class="page-header__actions">{header_actions()}</div></Show>
            </div>

            <div class="card card--compact transfers-toolbar">
                <div class="card__content toolbar">
                    <search::SearchBox query open=fields_open noun/>
                    <div class="tabs transfers-filter" role="group" aria-label="Filter by state">
                        {Filter::ALL.into_iter().map(|option| {
                            let label = option.display_label(is_download);
                            let selected = Memo::new(move |_| filter.get() == option);
                            let count = move || counts.with(|c| option.count(c));
                            view! {
                                <button type="button" class="tabs__tab" class:is-active=selected
                                    title=move || format!("{} {}", util::group_digits(count()), label.to_lowercase())
                                    aria-pressed=move || selected.get().to_string()
                                    on:click=move |_| filter.set(option)>
                                    {label}
                                    <span class="transfers-tab-count tabular">{move || util::short_count(count())}</span>
                                </button>
                            }
                        }).collect_view()}
                    </div>
                    <div class="btn-group transfers-view">
                        <Button variant="ghost"
                            icon=Signal::derive(move || if page.collapse.get() { "chevrons-up-down".to_owned() } else { "chevrons-down-up".to_owned() })
                            label=Signal::derive(move || if page.collapse.get() { "Expand folders".to_owned() } else { "Collapse folders".to_owned() })
                            on_click=Callback::new(move |_| page.collapse.update(|value| *value = !*value))/>
                        <Button variant="ghost" icon="rows-4" label="Compact rows" pressed=compact
                            on_click=Callback::new(move |_| compact.update(|value| *value = !*value))/>
                    </div>
                </div>
                <Show when=move || fields_open.get()>
                    <div class="card__content stack stack--sm transfers-filters"><QueryFields query fields=search::FIELDS id="transfers"/></div>
                </Show>
            </div>

            {move || load_error.get().map(|error| view! {
                <Alert variant="danger" title=format!("Could not load {noun}s")>{error}</Alert>
            })}
            {move || action_error.get().map(|error| view! {
                <Alert variant="danger" title="Some actions failed"
                    on_dismiss=Callback::new(move |()| action_error.set(None))>{error}</Alert>
            })}

            {move || if loading.get() {
                view! { <div class="card"><Loading label=format!("Loading {noun}s") show_label=true/></div> }.into_any()
            } else if empty.get() && !filtering.get() && load_error.with(Option::is_none) {
                let href = empty_href.clone();
                view! {
                    <div class="card transfers-empty">
                        <EmptyState icon=if is_download { "download" } else { "upload" }
                            title=empty_title>
                            {(!is_download).then(|| view! {
                                <p class="muted text-sm">"Uploads start when another user requests a file you share."</p>
                            })}
                            <Button variant="primary" icon=empty_icon text=empty_action href=href/>
                        </EmptyState>
                    </div>
                }.into_any()
            } else if no_matches.get() && filtering.get() && load_error.with(Option::is_none) {
                view! {
                    <div class="card transfers-empty">
                        <EmptyState icon="list-filter" title=format!("No {noun}s match")>
                            <Button text="Clear filters" icon="x" on_click=Callback::new(move |_| {
                                query.set(String::new());
                                filter.set(Filter::All);
                            })/>
                        </EmptyState>
                    </div>
                }.into_any()
            } else {
                ().into_any()
            }}

            <div class="transfers-groups stack" hidden=loading>
                <For each=move || layout.with(|layout| layout.iter().map(|user| user.username.clone()).collect::<Vec<_>>())
                    key=String::clone children=move |username: String| view! {
                        <groups::TransferGroup username page/>
                    }/>
            </div>

            <Pager page=page_index pages label=format!("{} pages", title)/>
            <SelectionBar page/>
            <groups::DetailsDialog page/>
            <Modal open=confirm_clear size="sm"
                on_close=Callback::new(move |()| confirm_clear.set(false))
                title=format!("Clear all completed {noun}s?")
                content=format!("This removes successful, failed and cancelled {noun}s from every page, including those hidden by filters. Files stay on disk.")
                actions=vec![
                    ModalAction::new("Keep them"),
                    ModalAction::new("Clear all completed").negative().on_click(clear_completed),
                ]/>
            <Modal open=confirm_cancel size="sm"
                on_close=Callback::new(move |()| confirm_cancel.set(false))
                title=format!("Cancel all {noun}s?")
                actions=vec![
                    ModalAction::new("Keep them"),
                    ModalAction::new("Cancel all").negative().on_click(move || {
                        let query = query.with_untracked(|text| TransferQuery::parse(text));
                        let now = Timestamp::now();
                        change.run((Operation::Cancel, page.targets(Operation::Cancel, None,
                            |entry| query.matches(&entry.searchable, now))));
                    }),
                ]>
                <p>{move || {
                    let text = query.with(|query| query.trim().to_owned());
                    if text.is_empty() {
                        format!("Every queued and active {noun} stops. Finished transfers are not affected.")
                    } else {
                        format!("Every queued and active {noun} that matches “{text}” stops. Others continue.")
                    }
                }}</p>
            </Modal>
        </div>
    }
}

/// The name peers see for the one shared folder, or `None` with several (or none).
fn single_share_root(shares: &[Share]) -> Option<String> {
    let mut roots = shares
        .iter()
        .filter(|share| !share.is_excluded)
        .filter_map(|share| share.remote_path.clone());
    let root = roots.next()?;
    roots.next().is_none().then_some(root)
}

/// Writes a fresh snapshot into the per-row signals and the index, touching only what
/// changed.
fn apply_snapshot(
    list: &[Transfer],
    rows: StoredValue<HashMap<String, ArcRwSignal<Transfer>>>,
    index: RwSignal<Vec<Entry>>,
    speed: RwSignal<f64>,
) {
    let entries = index.with_untracked(|current| {
        let changed = current.len() != list.len()
            || current
                .iter()
                .zip(list)
                .any(|(entry, file)| !entry.matches(file));
        changed.then(|| list.iter().map(Entry::new).collect::<Vec<_>>())
    });
    let total_speed = list
        .iter()
        .filter(|file| file.state == State::InProgress)
        .map(|file| file.average_speed)
        .sum::<f64>();
    rows.update_value(|map| {
        if entries.is_some() && !map.is_empty() {
            let ids = list
                .iter()
                .map(|file| file.id.as_str())
                .collect::<HashSet<_>>();
            map.retain(|id, _| ids.contains(id.as_str()));
        }
        for file in list {
            if let Some(signal) = map.get(&file.id) {
                if signal.with_untracked(|old| old != file) {
                    signal.set(file.clone());
                }
            } else {
                map.insert(file.id.clone(), ArcRwSignal::new(file.clone()));
            }
        }
    });
    if let Some(entries) = entries {
        index.set(entries);
    }
    if speed.get_untracked() != total_speed {
        speed.set(total_speed);
    }
}

/// Live totals for the whole daemon, independent of the filters below.
#[component]
fn UploadStats() -> impl IntoView {
    let metrics = expect_context::<super::app::AppContext>().metrics;
    let value = move |f: fn(&slskr_types::telemetry::CurrentMetrics) -> String| {
        Signal::derive(move || metrics.with(f))
    };
    view! {
        <section class="stats" aria-label="All uploads">
            <Stat label="Uploading" value=value(|m| util::format_speed(m.uploads.in_progress.total_speed))
                hint=value(|m| util::plural(m.uploads.in_progress.users, "user", "users"))/>
            <Stat label="Slots in use" value=value(|m| format!("{} / {}", m.upload_slots.used, m.upload_slots.limit))
                hint="One per user"/>
            <Stat label="Queued" value=value(|m| util::plural(m.uploads.queued.files, "file", "files"))
                hint=value(|m| format!("{} · {}", util::format_bytes(m.uploads.queued.bytes as f64),
                    util::plural(m.uploads.queued.users, "user", "users")))/>
            <Stat label="Sent since startup" value=value(|m| util::format_bytes(m.uploads.completed.bytes as f64))
                hint=value(|m| util::plural(m.uploads.completed.succeeded, "file", "files"))/>
        </section>
    }
}

/// The total and the current speed; the tabs below count each state.
fn summary_badges(counts: Counts, speed: f64) -> impl IntoView {
    let total = format!(
        "{} · {}",
        util::plural(counts.files, "file", "files"),
        util::format_bytes(counts.bytes as f64)
    );
    view! {
        {(counts.files > 0).then(|| view! { <Badge variant="outline" text=total/> })}
        {(speed > 0.0).then(|| view! {
            <Badge variant="primary" icon="arrow-down" text=util::format_speed(speed) title="Current speed"/>
        })}
    }
}

/// The floating bar with actions for the selected rows.
#[component]
fn SelectionBar(page: Page) -> impl IntoView {
    let Page {
        direction,
        selected,
        busy,
        connected,
        change,
        ..
    } = page;
    let info = Memo::new(move |_| {
        selected.with(|selected| {
            page.index.with(|index| {
                let mut count = 0;
                let (mut retry, mut cancel, mut remove) = (false, false, false);
                for entry in index.iter().filter(|entry| selected.contains(&entry.id)) {
                    count += 1;
                    retry |= Operation::Retry.allows(direction, entry.state);
                    cancel |= Operation::Cancel.allows(direction, entry.state);
                    remove |= Operation::Remove.allows(direction, entry.state);
                }
                (count, retry, cancel, remove)
            })
        })
    });
    let run = move |operation| {
        let files = selected.with_untracked(|selected| page.entries(selected));
        change.run((operation, files));
    };
    view! {
        <Show when=move || info.with(|(count, ..)| *count > 0)>
            <div class="transfers-selection" role="region" aria-label="Selected transfers">
                <span class="transfers-selection__count">
                    {move || info.with(|(count, ..)| format!("{count} selected"))}
                </span>
                <div class="transfers-selection__actions">
                    <Show when=move || info.with(|(_, retry, ..)| *retry)>
                        <Button size="sm" icon="rotate-cw" text="Retry"
                            disabled=Signal::derive(move || busy.get() || !connected.get())
                            on_click=Callback::new(move |_| run(Operation::Retry))/>
                    </Show>
                    <Show when=move || info.with(|(_, _, cancel, _)| *cancel)>
                        <Button size="sm" variant="danger-outline" icon="circle-x" text="Cancel"
                            disabled=busy on_click=Callback::new(move |_| run(Operation::Cancel))/>
                    </Show>
                    <Show when=move || info.with(|(.., remove)| *remove)>
                        <Button size="sm" icon="trash-2" text="Remove"
                            disabled=busy on_click=Callback::new(move |_| run(Operation::Remove))/>
                    </Show>
                    <Button size="sm" variant="ghost" icon="x" label="Clear selection"
                        on_click=Callback::new(move |_| selected.set(HashSet::new()))/>
                </div>
            </div>
        </Show>
    }
}

async fn retry(files: Vec<Entry>) -> BTreeSet<String> {
    let mut requests: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
    for file in files {
        requests
            .entry((file.username, file.root))
            .or_default()
            .insert(file.filename, file.size);
    }
    let mut errors = BTreeSet::new();
    for ((username, root), files) in requests {
        let body = EnqueueDownloadsRequest {
            downloads: EnqueueDownloads {
                username,
                files: files
                    .into_iter()
                    .map(|(filename, size)| DownloadFile { filename, size })
                    .collect(),
            },
            root,
        };
        match api::post::<_, EnqueuedDownloads>("/transfers/downloads", &body).await {
            Ok(response) => errors.extend(response.failed.into_iter().map(|failure| failure.error)),
            Err(error) => {
                errors.insert(error.to_string());
            }
        }
    }
    errors
}

async fn change_transfers(
    direction: TransferDirection,
    operation: Operation,
    files: Vec<Entry>,
) -> BTreeSet<String> {
    let mut errors = BTreeSet::new();
    for file in files {
        let url = transfer_url(direction, &file.id);
        let result = if operation == Operation::Remove {
            api::request_text(Method::DELETE, &url, None).await
        } else {
            api::request_text(Method::POST, &format!("{url}/cancel"), None).await
        };
        if let Err(error) = result {
            errors.insert(error.to_string());
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, username: &str, filename: &str, state: State) -> Entry {
        let file = serde_json::json!({
            "id": id,
            "username": username,
            "direction": TransferDirection::Download,
            "filename": filename,
            "size": 10,
            "state": state,
            "requested_at": Timestamp::UNIX_EPOCH,
        });
        Entry::new(&serde_json::from_value(file).unwrap())
    }

    type Row = (String, String, Vec<String>);

    fn rows(layout: &[UserLayout]) -> Vec<Row> {
        layout
            .iter()
            .flat_map(|user| {
                user.directories.iter().map(|dir| {
                    (
                        user.username.clone(),
                        dir.directory.clone(),
                        dir.files.clone(),
                    )
                })
            })
            .collect()
    }

    fn row(user: &str, dir: &str, ids: &[&str]) -> Row {
        (
            user.into(),
            dir.into(),
            ids.iter().map(|id| (*id).to_owned()).collect(),
        )
    }

    #[test]
    fn layout_groups_by_user_and_directory_and_sorts_files() {
        let index = [
            entry("1", "bob", "@@a\\Dir\\b.mp3", State::Succeeded),
            entry("2", "alice", "@@x\\y.flac", State::InProgress),
            entry("3", "bob", "@@a\\Dir\\a.mp3", State::Errored),
            entry("4", "bob", "@@a\\Other\\c.mp3", State::QueuedRemotely),
        ];
        let layout = build_layout(&index, Filter::All, "");
        assert_eq!(
            rows(&layout),
            vec![
                row("bob", "@@a\\Dir", &["3", "1"]),
                row("bob", "@@a\\Other", &["4"]),
                row("alice", "@@x", &["2"]),
            ]
        );
        assert_eq!(layout[0].counts.files, 3);
        assert_eq!(layout[0].counts.failed, 1);
    }

    #[test]
    fn layout_applies_state_and_text_filters() {
        let index = [
            entry("1", "bob", "@@a\\Dir\\b.mp3", State::Succeeded),
            entry("2", "alice", "@@x\\Song.flac", State::InProgress),
            entry("3", "bob", "@@a\\Dir\\a.mp3", State::Cancelled),
        ];
        assert_eq!(
            rows(&build_layout(&index, Filter::Failed, "")),
            vec![row("bob", "@@a\\Dir", &["3"])]
        );
        assert_eq!(
            rows(&build_layout(&index, Filter::All, " SONG ")),
            vec![row("alice", "@@x", &["2"])]
        );
        assert_eq!(
            rows(&build_layout(&index, Filter::All, "user:bob -file:a.")),
            vec![row("bob", "@@a\\Dir", &["1"])]
        );
        assert!(build_layout(&index, Filter::Queued, "").is_empty());
    }

    #[test]
    fn active_and_queued_list_whole_users() {
        let index = [
            entry("1", "bob", "@@a\\Dir\\a.mp3", State::Succeeded),
            entry("2", "bob", "@@a\\Dir\\b.mp3", State::InProgress),
            entry("3", "bob", "@@a\\Dir\\c.mp3", State::QueuedRemotely),
            entry("4", "alice", "@@x\\y.flac", State::Succeeded),
            entry("5", "carol", "@@z\\q.flac", State::QueuedLocally),
        ];
        assert_eq!(
            rows(&build_layout(&index, Filter::Active, "")),
            vec![row("bob", "@@a\\Dir", &["1", "2", "3"])]
        );
        assert_eq!(
            rows(&build_layout(&index, Filter::Queued, "")),
            vec![
                row("bob", "@@a\\Dir", &["1", "2", "3"]),
                row("carol", "@@z", &["5"]),
            ]
        );
        // The text filter still narrows the files of a listed user.
        assert_eq!(
            rows(&build_layout(&index, Filter::Active, "b.mp3")),
            vec![row("bob", "@@a\\Dir", &["2"])]
        );
    }

    #[test]
    fn peer_summary_tracks_the_sending_file_and_oldest_eligible_request() {
        let at = |seconds| Timestamp::from_second(seconds).unwrap();
        let queued = |id, seconds| Entry {
            requested_at: at(seconds),
            ..entry(id, "peer", "album", State::QueuedLocally)
        };
        let entries = [
            entry("sending", "peer", "track", State::InProgress),
            queued("recent", 40),
            queued("old", 20),
            Entry {
                retry_at: Some(at(100)),
                ..queued("held", 10)
            },
        ];
        let peers = build_layout(&entries, Filter::All, "");
        assert_eq!(peers[0].sending.as_deref(), Some("sending"));
        assert_eq!(peers[0].oldest_queued, Some(at(20)));
    }

    #[test]
    fn queued_files_with_a_retry_time_are_retrying_and_show_why() {
        let at = |seconds: i64| Timestamp::from_second(seconds).unwrap();
        let held = |id: &str, retry: i64| Entry {
            retry_at: Some(at(retry)),
            ..entry(id, "dave", "@@d\\a.flac", State::QueuedLocally)
        };
        let failed = |id: &str, ended: i64, error: &str| Entry {
            ended_at: Some(at(ended)),
            error: Some(error.into()),
            ..entry(id, "dave", "@@d\\a.flac", State::Rejected)
        };
        let index = [
            failed("1", 10, "older"),
            failed("2", 20, "User was offline"),
            held("3", 300),
            held("4", 200),
            entry("5", "carol", "@@z\\q.flac", State::QueuedLocally),
        ];
        assert!(
            build_layout(&index, Filter::Queued, "")
                .iter()
                .all(|user| user.username == "carol")
        );
        let layout = build_layout(&index, Filter::Retrying, "");
        assert_eq!(
            rows(&layout),
            vec![row("dave", "@@d", &["1", "2", "3", "4"])]
        );
        assert_eq!(layout[0].counts.retrying, 2);
        assert_eq!(layout[0].retry_at, Some(at(200)));
        assert_eq!(
            layout[0].last_error,
            Some((at(20), "User was offline".to_owned()))
        );
    }
}
