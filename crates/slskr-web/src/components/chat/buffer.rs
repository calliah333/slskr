//! The IRC-style buffer shared by Chat and Rooms: a monospace line log (time, nick
//! column, text with a hanging indent, muted event lines, day changes), the input line
//! with slash commands, and small helpers. Styled by `assets/static/css/pages/chat.css`.

use std::sync::atomic::{AtomicU64, Ordering};

use jiff::{Timestamp, civil::Date};
use leptos::{ev::KeyboardEvent, html, prelude::*};
use leptos_router::NavigateOptions;
use slskr_types::conversations::{Conversation, SendMessage};

use crate::{
    components::app::AppContext,
    services::{api, util},
    ui::{Alert, Icon},
};

/// Sets `signal` only when the value differs, so unchanged polls do not re-render.
pub(crate) fn set_if_changed<T: PartialEq + Send + Sync + 'static>(signal: RwSignal<T>, value: T) {
    if signal.try_with_untracked(|current| *current != value) == Some(true) {
        let _ = signal.try_set(value);
    }
}

/// Whether the Soulseek server session is logged in (sending and acknowledging need it).
pub(crate) fn use_logged_in() -> Signal<bool> {
    let state = use_context::<AppContext>().map(|context| context.state);
    Signal::derive(move || state.is_some_and(|state| state.with(|s| s.server.state.is_logged_in())))
}

/// Our Soulseek username, once known.
pub(crate) fn use_own_nick() -> Signal<String> {
    let state = use_context::<AppContext>().map(|context| context.state);
    Signal::derive(move || {
        state
            .and_then(|state| state.with(|s| s.user.username.clone()))
            .unwrap_or_else(|| "me".to_owned())
    })
}

const OFFLINE_REASON: &str = "Not connected to the Soulseek server";

/// Why `text` cannot be sent to `buffer` (`""` when none is open; `hint` says how to open
/// one), as an error line.
pub(crate) fn send_problem(buffer: &str, logged_in: bool, hint: &str) -> Option<String> {
    if buffer.is_empty() {
        Some(hint.to_owned())
    } else if !logged_in {
        Some(format!("Not sent: {OFFLINE_REASON}"))
    } else {
        None
    }
}

/// The app path of a private conversation (the router adds `web.url_base`).
pub(crate) fn chat_path(nick: &str) -> String {
    format!("/chat?username={}", util::encode_uri_component(nick))
}

/// The app path of a room.
pub(crate) fn room_path(room: &str) -> String {
    format!("/rooms?room={}", util::encode_uri_component(room))
}

/// Navigates to `path` in place: no history entry, no scrolling.
pub(crate) fn replace_url(navigate: &impl Fn(&str, NavigateOptions), path: &str) {
    navigate(
        path,
        NavigateOptions {
            replace: true,
            scroll: false,
            ..Default::default()
        },
    );
}

/// `#`, or a lock for a private room.
pub(crate) fn room_sigil(private: bool) -> AnyView {
    if private {
        view! { <Icon name="lock" size="xs"/> }.into_any()
    } else {
        "#".into_any()
    }
}

/// The conversation list, without the server's `..` pseudo-user.
pub(crate) async fn fetch_conversations() -> Result<Vec<Conversation>, api::ApiError> {
    let mut list = api::get::<Vec<Conversation>>("/conversations").await?;
    list.retain(|conversation| conversation.username != "..");
    Ok(list)
}

/// `14:05` in local time.
pub(crate) fn clock(at: &Timestamp) -> String {
    util::local(*at).strftime("%H:%M").to_string()
}

/// The full local timestamp, for `title` attributes.
pub(crate) fn full_time(at: &Timestamp) -> String {
    util::local(*at)
        .strftime("%A, %-d %B %Y %H:%M:%S")
        .to_string()
}

/// A stable colour slot (`nick-0` … `nick-11`) for a nickname.
pub(crate) fn nick_color(nick: &str) -> String {
    // FNV-1a, as the owner's IRC client does: deterministic across sessions.
    let hash = nick.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!("nick-{}", hash % 12)
}

/// How an event line looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    /// `*` lines: joins, parts, ticker changes, command output.
    Info,
    /// `--` lines: connection changes.
    Status,
    /// `!` lines in the error colour.
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Body {
    Message { nick: String, text: String },
    Event { tone: Tone, text: String },
}

/// One line of a buffer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    /// Unique and stable (the list's `For` key).
    pub key: String,
    pub at: Timestamp,
    /// Sent by us (messages) or caused by us (local event lines): keeps the view at the
    /// bottom.
    pub own: bool,
    pub body: Body,
}

impl Entry {
    pub fn message(key: String, at: Timestamp, nick: String, own: bool, text: String) -> Self {
        Self {
            key,
            at,
            own,
            body: Body::Message { nick, text },
        }
    }
}

/// Local event lines of a page: `(buffer, entry)`; a `None` buffer shows in every buffer.
pub(crate) type Events = RwSignal<Vec<(Option<String>, Entry)>>;

/// Event lines kept per buffer: a busy room adds joins and parts all day.
const EVENT_LIMIT: usize = 200;

/// Adds an event line now, dropping the oldest one of a full buffer.
pub(crate) fn push_event(
    events: Events,
    buffer: Option<String>,
    tone: Tone,
    own: bool,
    text: impl Into<String>,
) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let entry = Entry {
        key: format!("event:{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        at: Timestamp::now(),
        own,
        body: Body::Event {
            tone,
            text: text.into(),
        },
    };
    events.try_update(|events| {
        let mut kept = events
            .iter()
            .enumerate()
            .filter(|(_, (scope, _))| *scope == buffer);
        let oldest = kept.next().map(|(index, _)| index);
        if let Some(oldest) = oldest.filter(|_| kept.count() + 1 >= EVENT_LIMIT) {
            events.remove(oldest);
        }
        events.push((buffer, entry));
    });
}

/// The messages of a buffer with its event lines, in time order.
pub(crate) fn merge(mut messages: Vec<Entry>, events: Events, buffer: &str) -> Vec<Entry> {
    events.with(|events| {
        messages.extend(
            events
                .iter()
                .filter(|(scope, _)| scope.as_deref().is_none_or(|s| s == buffer))
                .map(|(_, entry)| entry.clone()),
        );
    });
    messages.sort_by_key(|entry| entry.at);
    messages
}

/// Rows the buffer renders: day changes and lines.
#[derive(Clone, Debug, PartialEq)]
enum Row {
    Day(Date),
    Line { entry: Entry, repeat: bool },
}

impl Row {
    fn key(&self) -> String {
        match self {
            Row::Day(day) => format!("day:{day}"),
            Row::Line { entry, repeat } => format!("{}:{repeat}", entry.key),
        }
    }
}

fn local_day(at: &Timestamp) -> Date {
    util::local(*at).date()
}

fn rows(entries: &[Entry]) -> Vec<Row> {
    let mut out = Vec::with_capacity(entries.len() + 4);
    let mut previous: Option<&Entry> = None;
    for entry in entries {
        let day = local_day(&entry.at);
        let new_day = previous.is_none_or(|p| local_day(&p.at) != day);
        // The first line is preceded by its day so the date of old history is clear.
        if new_day {
            out.push(Row::Day(day));
        }
        let repeat = !new_day
            && match (&entry.body, previous.map(|p| &p.body)) {
                (Body::Message { nick, .. }, Some(Body::Message { nick: last, .. })) => {
                    nick == last
                }
                _ => false,
            };
        out.push(Row::Line {
            entry: entry.clone(),
            repeat,
        });
        previous = Some(entry);
    }
    out
}

/// Within this distance of the end the log counts as scrolled to the bottom.
const BOTTOM_SLACK_PX: i32 = 48;

/// The scrolling line log of one buffer.
///
/// Keeps the newest line in view while the reader is at the bottom; when they have
/// scrolled up, new lines show a "New messages" pill instead of moving the log.
/// Changing `scope` (another buffer) jumps to the newest line.
#[component]
pub(crate) fn BufferView(
    #[prop(into)] entries: Signal<Vec<Entry>>,
    #[prop(into)] scope: Signal<String>,
    /// Our nickname (emphasised).
    #[prop(into)]
    own_nick: Signal<String>,
    /// Accessible name of the log.
    #[prop(into)]
    label: Signal<String>,
    /// Shown (centered) when the buffer has no lines.
    empty: ViewFn,
) -> impl IntoView {
    let rows = Memo::new(move |_| entries.with(|entries| rows(entries)));
    let is_empty = Memo::new(move |_| entries.with(Vec::is_empty));
    let scroller = NodeRef::<html::Div>::new();
    let end = NodeRef::<html::Div>::new();
    let pinned = StoredValue::new(true);
    let unseen = RwSignal::new(false);
    let seen = StoredValue::new((None::<String>, None::<String>));

    let jump_to_bottom = move || {
        request_animation_frame(move || {
            if let Some(el) = scroller.try_get_untracked().flatten() {
                el.set_scroll_top(el.scroll_height());
            }
        });
    };
    Effect::new(move |_| {
        let scope = scope.get();
        let last = entries.with(|entries| entries.last().map(|e| (e.key.clone(), e.own)));
        let (previous_scope, previous_last) = seen.get_value();
        seen.set_value((Some(scope.clone()), last.as_ref().map(|l| l.0.clone())));
        let Some((last_key, last_own)) = last else {
            pinned.set_value(true);
            unseen.set(false);
            return;
        };
        if previous_scope.as_deref() != Some(scope.as_str()) || previous_last.is_none() {
            pinned.set_value(true);
            unseen.set(false);
            jump_to_bottom();
        } else if previous_last.as_deref() != Some(last_key.as_str()) {
            if pinned.get_value() || last_own {
                jump_to_bottom();
            } else {
                unseen.set(true);
            }
        }
    });
    let on_scroll = move |_| {
        if let Some(el) = scroller.get_untracked() {
            let distance = el.scroll_height() - el.scroll_top() - el.client_height();
            let at_bottom = distance < BOTTOM_SLACK_PX;
            pinned.set_value(at_bottom);
            if at_bottom && unseen.get_untracked() {
                unseen.set(false);
            }
        }
    };
    let show_newest = move |_| {
        unseen.set(false);
        if let Some(end) = end.get_untracked() {
            let options = web_sys::ScrollIntoViewOptions::new();
            options.set_behavior(web_sys::ScrollBehavior::Smooth);
            end.scroll_into_view_with_scroll_into_view_options(&options);
        }
    };

    view! {
        <div class="buffer-wrap">
            <div class="buffer" node_ref=scroller role="log" aria-label=move || label.get()
                tabindex="0" on:scroll=on_scroll>
                <Show when=move || !is_empty.get()
                    fallback=move || view! { <div class="buffer__empty">{empty.run()}</div> }>
                    <For each=move || rows.get() key=Row::key children=move |row| match row {
                        Row::Day(day) => view! {
                            <div class="line line--day" role="separator">
                                {format!("\u{2014} {} \u{2014}", day.strftime("%A, %-d %B %Y"))}
                            </div>
                        }.into_any(),
                        Row::Line { entry, repeat } => line_view(entry, repeat, own_nick).into_any(),
                    }/>
                </Show>
                <div class="buffer__end" node_ref=end aria-hidden="true"></div>
            </div>
            <Show when=move || unseen.get()>
                <button type="button" class="buffer__pill" on:click=show_newest>
                    "New messages"<Icon name="arrow-down" size="sm"/>
                </button>
            </Show>
        </div>
    }
}

/// Keep chat content as text nodes, making only recognized web URLs interactive.
fn message_text(text: &str) -> impl IntoView + use<> {
    let mut finder = linkify::LinkFinder::new();
    finder
        .kinds(&[linkify::LinkKind::Url])
        .url_must_have_scheme(false);
    finder.spans(text).map(|span| {
        let label = span.as_str().to_owned();
        if span.kind().is_some() {
            let href = if label.get(..4).is_some_and(|prefix| prefix.eq_ignore_ascii_case("www.")) {
                Some(format!("https://{label}"))
            } else {
                label.split_once("://").and_then(|(scheme, _)| {
                    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
                        .then(|| label.clone())
                })
            };
            if let Some(href) = href {
                return view! { <a href=href target="_blank" rel="noopener noreferrer">{label}</a> }.into_any();
            }
        }
        label.into_any()
    }).collect_view()
}

fn line_view(entry: Entry, repeat: bool, own_nick: Signal<String>) -> impl IntoView {
    let title = full_time(&entry.at);
    let datetime = entry.at.to_string();
    let time = view! {
        <time class="line__time" datetime=datetime title=title>{clock(&entry.at)}</time>
    };
    match entry.body {
        Body::Message { nick, text } => {
            let color = nick_color(&nick);
            let own_nick_name = nick.clone();
            let title_nick = nick.clone();
            let own = entry.own;
            let is_own = move || own || own_nick.with(|o| *o == own_nick_name);
            view! {
                <div class="line line--msg" class:line--own=is_own class:line--repeat=repeat>
                    {time}
                    <span class="line__from"><bdi class=format!("line__nick {color}") title=title_nick>{nick}</bdi></span>
                    <span class="line__text">{message_text(&text)}</span>
                </div>
            }
            .into_any()
        }
        Body::Event { tone, text } => {
            let (class, marker) = match tone {
                Tone::Info => ("line line--event", "*"),
                Tone::Status => ("line line--event line--status", "--"),
                Tone::Error => ("line line--event line--error", "!"),
            };
            view! {
                <div class=class role=(tone == Tone::Error).then_some("alert")>
                    {time}
                    <span class="line__from" aria-hidden="true">{marker}</span>
                    <span class="line__text">{text}</span>
                </div>
            }
            .into_any()
        }
    }
}

/// The input line under a buffer: our nick, a textarea that grows to about five lines
/// (Enter sends, Shift+Enter adds a line, Up on an empty line recalls the last one).
#[component]
pub(crate) fn InputLine(
    draft: RwSignal<String>,
    /// Gets the text (the draft is cleared first).
    #[prop(into)]
    on_submit: Callback<String>,
    /// When not, a hint says so; the line stays usable for commands.
    #[prop(into)]
    logged_in: Signal<bool>,
    #[prop(into)] placeholder: Signal<String>,
    #[prop(into)] nick: Signal<String>,
    /// The textarea's id (a hook for tests and for focusing it).
    #[prop(into)]
    input_id: String,
) -> impl IntoView {
    let textarea = NodeRef::<html::Textarea>::new();
    let history = StoredValue::new(Vec::<String>::new());
    let can_send = move || draft.with(|d| !d.trim().is_empty());
    let resize = move || {
        if let Some(el) = textarea.get_untracked() {
            let _ = el.set_attribute("style", "height:auto");
            let height = el.scroll_height();
            let _ = el.set_attribute("style", &format!("height:{height}px"));
        }
    };
    // Also resizes after the draft is cleared by sending.
    Effect::new(move |_| {
        draft.track();
        resize();
    });
    let send = move || {
        if !can_send() {
            return;
        }
        let text = draft.get_untracked();
        history.update_value(|h| {
            h.push(text.clone());
            if h.len() > 50 {
                h.remove(0);
            }
        });
        draft.set(String::new());
        on_submit.run(text);
    };
    let on_keydown = move |ev: KeyboardEvent| {
        if ev.key() == "Enter" && !ev.shift_key() && !ev.is_composing() {
            ev.prevent_default();
            send();
        } else if ev.key() == "ArrowUp"
            && draft.with_untracked(String::is_empty)
            && let Some(last) = history.with_value(|h| h.last().cloned())
        {
            ev.prevent_default();
            draft.set(last);
        }
    };
    let hint_id = format!("{input_id}-hint");
    view! {
        <form class="inputline" on:submit=move |ev| { ev.prevent_default(); send(); }>
            <div class="inputline__box">
                <span class=move || format!("inputline__nick {}", nick_color(&nick.get())) title="Your nickname">
                    {move || nick.get()}
                </span>
                <textarea
                    id=input_id
                    node_ref=textarea
                    class="inputline__input"
                    rows="1"
                    spellcheck="true"
                    aria-label=move || placeholder.get()
                    aria-describedby=hint_id.clone()
                    placeholder=move || placeholder.get()
                    prop:value=move || draft.get()
                    on:input=move |ev| draft.set(event_target_value(&ev))
                    on:keydown=on_keydown
                ></textarea>
                <button type="submit" class="btn btn--ghost btn--icon btn--sm inputline__send"
                    aria-label="Send" title="Send" disabled=move || !can_send()>
                    <Icon name="send"/>
                </button>
            </div>
            <p class="inputline__hint" id=hint_id>
                {move || (!logged_in.get()).then(|| view! {
                    <span class="inputline__offline"><Icon name="wifi-off" size="xs"/>{OFFLINE_REASON}</span>
                })}
            </p>
        </form>
    }
}

/// A slash command typed in the input line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// Plain text to send (`//text` sends `/text`).
    Say(String),
    Join(String),
    Part,
    Query(String),
    Msg(String, String),
    Help,
    /// A problem to show as an error line.
    Invalid(String),
}

const HELP: [&str; 6] = [
    "Commands:",
    "/join <room>  join a room (a leading # is optional)",
    "/part  leave this room, or close this conversation",
    "/query <nick>  open a private conversation",
    "/msg <nick> <text>  send a private message",
    "//text  send text that starts with /",
];

pub(crate) fn parse_command(text: &str) -> Command {
    let Some(rest) = text.strip_prefix('/') else {
        return Command::Say(text.to_owned());
    };
    if rest.starts_with('/') {
        return Command::Say(rest.to_owned());
    }
    let (name, args) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(name, args)| (name, args.trim()));
    match name.to_lowercase().as_str() {
        "join" | "j" => {
            let room = args.strip_prefix('#').unwrap_or(args).trim();
            if room.is_empty() {
                Command::Invalid("Usage: /join <room>".to_owned())
            } else {
                Command::Join(room.to_owned())
            }
        }
        "part" | "leave" | "close" => Command::Part,
        "query" | "q" => {
            if args.is_empty() {
                Command::Invalid("Usage: /query <nick>".to_owned())
            } else {
                Command::Query(args.to_owned())
            }
        }
        "msg" | "m" => match args.split_once(char::is_whitespace) {
            Some((nick, text)) if !text.trim().is_empty() => {
                Command::Msg(nick.to_owned(), text.trim().to_owned())
            }
            _ => Command::Invalid("Usage: /msg <nick> <text>".to_owned()),
        },
        "help" | "?" => Command::Help,
        "me" => {
            Command::Invalid("/me is not supported: Soulseek has no action messages".to_owned())
        }
        other => Command::Invalid(format!("Unknown command /{other}; try /help")),
    }
}

async fn post(path: &str, body: &impl serde::Serialize) -> Result<(), String> {
    api::post_text(path, body)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Joins a room on the server.
pub(crate) async fn join_room(name: &str) -> Result<(), String> {
    let name = name.to_owned();
    post("/rooms/joined", &slskr_types::rooms::JoinRoom { name }).await
}

/// Sends a private message.
pub(crate) async fn send_private(nick: &str, text: &str) -> Result<(), String> {
    let path = format!(
        "/conversations/{}/messages",
        util::encode_uri_component(nick)
    );
    post(
        &path,
        &SendMessage {
            message: text.to_owned(),
        },
    )
    .await
}

/// Says `text` in a joined room.
pub(crate) async fn send_to_room(room: &str, text: &str) -> Result<(), String> {
    let path = format!(
        "/rooms/joined/{}/messages",
        util::encode_uri_component(room)
    );
    post(
        &path,
        &SendMessage {
            message: text.to_owned(),
        },
    )
    .await
}

/// Lists the slash commands in `buffer`.
pub(crate) fn show_help(events: Events, buffer: &str) {
    for line in HELP {
        push_event(events, Some(buffer.to_owned()), Tone::Info, true, line);
    }
}

/// Adds "Connected"/"Disconnected" lines to every buffer when the server session changes.
pub(crate) fn announce_connection(events: Events, logged_in: Signal<bool>) {
    let previous = StoredValue::new(None::<bool>);
    Effect::new(move |_| {
        let now = logged_in.get();
        if let Some(before) = previous.get_value()
            && before != now
        {
            let text = if now {
                "Connected to the Soulseek server"
            } else {
                "Disconnected from the Soulseek server"
            };
            push_event(events, None, Tone::Status, false, text);
        }
        previous.set_value(Some(now));
    });
}

/// The latest polling problem, while it lasts (action errors go into the buffer).
#[component]
pub(crate) fn PollProblem(poll_error: RwSignal<Option<String>>) -> impl IntoView {
    view! {
        {move || poll_error.get().map(|e| view! {
            <div class="messenger__alerts">
                <Alert variant="warning" title="Could not refresh"><p>{e}</p></Alert>
            </div>
        })}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    fn message(key: &str, nick: &str, minute: u32) -> Entry {
        Entry::message(
            key.into(),
            format!("2026-11-22T12:{minute:02}:00Z").parse().unwrap(),
            nick.into(),
            false,
            "x".into(),
        )
    }

    #[test]
    fn a_full_buffer_drops_its_oldest_event_line() {
        let owner = Owner::new();
        owner.set();
        let events = Events::new(Vec::new());
        let push = |buffer: &str, text: &str| {
            push_event(events, Some(buffer.into()), Tone::Info, false, text);
        };
        push("quiet", "first");
        for n in 0..EVENT_LIMIT + 3 {
            push("busy", &n.to_string());
        }
        assert_eq!(merge(Vec::new(), events, "quiet").len(), 1);
        let busy = merge(Vec::new(), events, "busy");
        assert_eq!(busy.len(), EVENT_LIMIT);
        assert_matches!(&busy[0].body, Body::Event { text, .. } if text == "3");
    }

    #[test]
    fn marks_repeated_nicks() {
        let entries = [
            message("a", "dave", 0),
            message("b", "dave", 1),
            message("c", "eve", 2),
        ];
        let repeats: Vec<bool> = rows(&entries)
            .into_iter()
            .filter_map(|row| match row {
                Row::Line { repeat, .. } => Some(repeat),
                Row::Day(_) => None,
            })
            .collect();
        assert_eq!(repeats, [false, true, false]);
    }

    #[test]
    fn parses_commands() {
        assert_eq!(parse_command("hello"), Command::Say("hello".into()));
        assert_eq!(parse_command("//etc"), Command::Say("/etc".into()));
        assert_eq!(
            parse_command("/join #indie rock"),
            Command::Join("indie rock".into())
        );
        assert_eq!(
            parse_command("/msg bob hi there"),
            Command::Msg("bob".into(), "hi there".into())
        );
        assert_eq!(parse_command("/query bob"), Command::Query("bob".into()));
        assert_eq!(parse_command("/part"), Command::Part);
        assert_matches!(parse_command("/me waves"), Command::Invalid(_));
        assert_matches!(parse_command("/nope"), Command::Invalid(_));
        assert_matches!(parse_command("/msg bob"), Command::Invalid(_));
    }

    #[test]
    fn nick_colors_are_stable() {
        assert_eq!(nick_color("dave"), nick_color("dave"));
    }
}
