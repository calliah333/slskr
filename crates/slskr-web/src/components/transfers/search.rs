//! The search of the transfer lists: one text (`slskr_types::transfer_query`) with fields.

use leptos::prelude::*;
use slskr_types::transfer_query::QueryKey;

use crate::{
    components::query_fields::{FiltersButton, QueryField, SIZE_HINT, field},
    ui::Icon,
};

/// Local storage key: whether the filter fields are shown (downloads and uploads).
pub(super) const OPEN_KEY: &str = "slskr-transfer-search-open";

const AGE_HINT: &str = "Use h, d, w, m or y, such as 7d";
pub(super) const FIELDS: &[QueryField<QueryKey>] = &[
    field(QueryKey::User, "User", "Name", ""),
    field(QueryKey::Folder, "Folder", "Part of the path", ""),
    field(QueryKey::File, "File name", "Part of the name", ""),
    field(QueryKey::Extension, "File type", "flac, mp3", ""),
    field(QueryKey::Error, "Error", "Part of the message", ""),
    field(QueryKey::MinSize, "Min size", "10 MB", SIZE_HINT),
    field(QueryKey::MaxSize, "Max size", "1 GB", SIZE_HINT),
    field(QueryKey::Newer, "Newer than", "7d", AGE_HINT),
    field(QueryKey::Older, "Older than", "12h", AGE_HINT),
];

/// The search box and the button that shows the fields.
#[component]
pub(super) fn SearchBox(
    query: RwSignal<String>,
    open: RwSignal<bool>,
    noun: &'static str,
) -> impl IntoView {
    view! {
        <div class="input-group transfers-search">
            <div class="input-icon">
                <Icon name="search"/>
                <input class="input" type="search" aria-label=format!("Search {noun}s") autocomplete="off"
                    placeholder="Search users, folders and files, e.g. flac -live"
                    aria-keyshortcuts="/" title="Press / to search"
                    prop:value=query on:input=move |event| query.set(event_target_value(&event))/>
            </div>
            <FiltersButton query fields=FIELDS open/>
        </div>
    }
}
