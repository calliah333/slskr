//! The buffer list shared by Chat and Rooms (sections "Rooms" and "Messages", like an
//! IRC client) and the "New message" dialog.

use leptos::prelude::*;
use slskr_types::conversations::Conversation;

use super::buffer::{nick_color, room_sigil};
use crate::ui::{Icon, Modal, form::focus_soon};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RoomRow {
    pub name: String,
    pub users: Option<usize>,
    pub unread: u32,
    pub private: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct QueryRow {
    pub nick: String,
    pub unread: u32,
}

/// The rows of `conversations`, plus `extra` (a new conversation) when not among them,
/// by nickname.
pub(crate) fn query_rows(conversations: &[Conversation], extra: Option<String>) -> Vec<QueryRow> {
    let mut rows: Vec<QueryRow> = conversations
        .iter()
        .map(|c| QueryRow {
            nick: c.username.clone(),
            unread: c.unacknowledged_count,
        })
        .collect();
    if let Some(nick) = extra
        && !rows.iter().any(|r| r.nick == nick)
    {
        rows.push(QueryRow { nick, unread: 0 });
    }
    rows.sort_by_key(|r| r.nick.to_lowercase());
    rows
}

#[component]
pub(crate) fn BufferList(
    /// The page title (the sidebar heading).
    title: &'static str,
    #[prop(into)] rooms: Signal<Vec<RoomRow>>,
    #[prop(into)] queries: Signal<Vec<QueryRow>>,
    /// The open room, if the open buffer is a room.
    #[prop(into)]
    active_room: Signal<Option<String>>,
    /// The open conversation, if the open buffer is a query.
    #[prop(into)]
    active_query: Signal<Option<String>>,
    #[prop(into)] rooms_loaded: Signal<bool>,
    #[prop(into)] queries_loaded: Signal<bool>,
    on_room: Callback<String>,
    on_query: Callback<String>,
    on_join: Callback<()>,
    on_new: Callback<()>,
) -> impl IntoView {
    let room_list = move || {
        view! {
            <ul class="buffers__list room-menu" role="list">
                <For each=move || rooms.get() key=|row| row.clone() children=move |row| {
                    let meta = (row.unread == 0).then(|| row.users.map(|n| view! {
                        <span class="buffer-item__meta" title=format!("{n} users")>{n}</span>
                    })).flatten();
                    buffer_item("room-item", row.name, "buffer-item__name truncate".to_owned(),
                        room_sigil(row.private), row.unread, meta, active_room, on_room)
                }/>
            </ul>
        }
    };
    let query_list = move || {
        view! {
            <ul class="buffers__list conversation-menu" role="list">
                <For each=move || queries.get() key=|row| row.clone() children=move |row| {
                    let class = format!("buffer-item__name truncate {}", nick_color(&row.nick));
                    buffer_item("conversation-item", row.nick, class, "@".into_any(), row.unread,
                        None::<AnyView>, active_query, on_query)
                }/>
            </ul>
        }
    };
    view! {
        <aside class="messenger__sidebar buffers" aria-label="Buffers">
            <h1 class="sr-only">{title}</h1>
            {section("rooms", "Rooms", "Join room", "room-join-button", "Join a room",
                rooms_loaded, Signal::derive(move || rooms.with(Vec::is_empty)), on_join, room_list)}
            {section("queries", "Messages", "New message", "chat-new-button", "Start a conversation",
                queries_loaded, Signal::derive(move || queries.with(Vec::is_empty)), on_new, query_list)}
        </aside>
    }
}

/// A section of the buffer list: its heading with an add button (`add`, also the hook
/// class `add_class`), then `list`, or `empty` (which also adds) when there are no rows.
#[allow(clippy::too_many_arguments)]
fn section<V: IntoView + 'static>(
    id: &'static str,
    title: &'static str,
    add: &'static str,
    add_class: &'static str,
    empty: &'static str,
    loaded: Signal<bool>,
    is_empty: Signal<bool>,
    on_add: Callback<()>,
    list: impl Fn() -> V + Send + Sync + 'static,
) -> impl IntoView {
    let heading = format!("buffers-{id}");
    let list = StoredValue::new(list);
    view! {
        <section class="buffers__section" aria-labelledby=heading.clone()>
            <div class="buffers__head">
                <h2 class="buffers__title" id=heading.clone()>{title}</h2>
                <button type="button" class=format!("btn btn--ghost btn--xs btn--icon {add_class}")
                    aria-label=add title=add on:click=move |_| on_add.run(())>
                    <Icon name="plus"/>
                </button>
            </div>
            <Show when=move || loaded.get() fallback=|| view! { <p class="buffers__empty">"Loading\u{2026}"</p> }>
                <Show when=move || !is_empty.get() fallback=move || view! {
                    <button type="button" class="buffers__empty buffers__empty--action" on:click=move |_| on_add.run(())>
                        <Icon name="plus" size="sm"/>{empty}
                    </button>
                }>
                    {list.with_value(|list| list())}
                </Show>
            </Show>
        </section>
    }
}

/// One buffer of the list: sigil, name, then the unread count or `meta`.
#[allow(clippy::too_many_arguments)]
fn buffer_item(
    hook: &'static str,
    name: String,
    name_class: String,
    sigil: AnyView,
    unread: u32,
    meta: Option<impl IntoView + 'static>,
    active: Signal<Option<String>>,
    on_click: Callback<String>,
) -> impl IntoView {
    let target = name.clone();
    let is_active = {
        let name = name.clone();
        move || active.with(|a| a.as_deref() == Some(name.as_str()))
    };
    view! {
        <li>
            <button type="button" class=format!("buffer-item {hook}")
                class:is-active=is_active.clone() class:is-unread={unread > 0}
                aria-current=move || is_active().then_some("page")
                on:click=move |_| on_click.run(target.clone())>
                <span class="buffer-item__sigil" aria-hidden="true">{sigil}</span>
                <span class=name_class>{name}</span>
                {(unread > 0).then(|| view! {
                    <span class="count">{unread}<span class="sr-only">" unread"</span></span>
                })}
                {meta}
            </button>
        </li>
    }
}

/// The "New message" dialog: asks for a nickname.
#[component]
pub(crate) fn NewMessage(open: RwSignal<bool>, on_start: Callback<String>) -> impl IntoView {
    let username = RwSignal::new(String::new());
    let problem = RwSignal::new(None::<&'static str>);
    Effect::new(move |_| {
        if open.get() {
            username.set(String::new());
            problem.set(None);
            focus_soon("#chat-new-username");
        }
    });
    let submit = move || {
        let name = username.get_untracked().trim().to_owned();
        if name.is_empty() {
            problem.set(Some("Enter a username."));
        } else if name == ".." {
            problem.set(Some("That is not a valid username."));
        } else {
            open.set(false);
            on_start.run(name);
        }
    };
    view! {
        <Modal open=open on_close=Callback::new(move |()| open.set(false)) size="sm"
            title="New message"
            footer=ViewFn::from(move || view! {
                <button type="button" class="btn" on:click=move |_| open.set(false)>"Cancel"</button>
                <button type="button" class="btn btn--primary chat-new-start" on:click=move |_| submit()>"Open conversation"</button>
            })>
            <form class="field" on:submit=move |ev| { ev.prevent_default(); submit(); }>
                <label class="label" for="chat-new-username">"Username"</label>
                <input class="input input--mono" id="chat-new-username" autocomplete="off" spellcheck="false"
                    aria-invalid=move || problem.with(Option::is_some).then_some("true")
                    aria-describedby="chat-new-username-error"
                    prop:value=move || username.get()
                    on:input=move |ev| { username.set(event_target_value(&ev)); problem.set(None); }/>
                {move || problem.get().map(|p| view! { <p class="error" id="chat-new-username-error" role="alert">{p}</p> })}
            </form>
        </Modal>
    }
}
