//! The "Filters" of a search box in the syntax of `slskr_types::query`: fields that read
//! and write its text term by term, so the text stays the only state.

use leptos::prelude::*;
use slskr_types::query::{
    QueryKeys, excluded, query_value, same_excluded, with_excluded, with_query_value,
};

use crate::ui::{
    Button,
    form::{Field, TextInput},
};

pub const SIZE_HINT: &str = "Use a size such as 10 MB";

/// The field of one key.
pub struct QueryField<K: 'static> {
    pub key: K,
    pub label: &'static str,
    pub example: &'static str,
    /// Shown for a value the key cannot have.
    pub hint: &'static str,
}

/// A row of a constant [`QueryField`] table.
pub const fn field<K>(
    key: K,
    label: &'static str,
    example: &'static str,
    hint: &'static str,
) -> QueryField<K> {
    QueryField {
        key,
        label,
        example,
        hint,
    }
}

/// Shows and hides the fields, and counts those in use (`extra`: controls beside them).
#[component]
pub fn FiltersButton<K: QueryKeys>(
    query: RwSignal<String>,
    fields: &'static [QueryField<K>],
    open: RwSignal<bool>,
    #[prop(into, optional)] extra: Signal<usize>,
) -> impl IntoView {
    let used = Memo::new(move |_| {
        query.with(|text| {
            let set = |field: &&QueryField<K>| !query_value(text, field.key).trim().is_empty();
            fields.iter().filter(set).count() + usize::from(!excluded::<K>(text).is_empty())
        }) + extra.get()
    });
    let text = Signal::derive(move || match used.get() {
        0 => "Filters".to_owned(),
        count => format!("Filters ({count})"),
    });
    view! {
        <Button icon="list-filter" text=text pressed=open
            on_click=Callback::new(move |_| open.update(|open| *open = !*open))/>
    }
}

/// The fields, one for what to leave out, and `children` (more controls). `id` starts the
/// ids of the inputs.
#[component]
pub fn QueryFields<K: QueryKeys>(
    query: RwSignal<String>,
    fields: &'static [QueryField<K>],
    id: &'static str,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView {
    // As typed: the search text does not keep a space after the last term.
    let typed = RwSignal::new(String::new());
    let exclude = Memo::new(move |_| {
        let written = query.with(|text| excluded::<K>(text));
        typed.with(|typed| {
            if same_excluded::<K>(typed, &written) {
                typed.clone()
            } else {
                written
            }
        })
    });
    view! {
        <div class="query-fields" role="group" aria-label="Filters">
            {fields.iter().map(|field| {
                let (key, hint) = (field.key, field.hint);
                let value = Memo::new(move |_| query.with(|text| query_value(text, key).to_owned()));
                let error = Signal::derive(move || {
                    let value = value.with(|value| value.trim().to_lowercase());
                    (!value.is_empty() && !key.accepts(&value)).then(|| hint.to_owned())
                });
                view! {
                    <Field id=format!("{id}-{}", key.name()) label=field.label error>
                        <TextInput value placeholder=field.example autocomplete="off"
                            on_input=move |value: String| {
                                query.update(|text| *text = with_query_value(text, key, &value));
                            }/>
                    </Field>
                }
            }).collect_view()}
            {children.map(|children| children())}
            <Field id=format!("{id}-exclude") label="Exclude">
                <TextInput value=exclude placeholder="live ext:mp3" autocomplete="off"
                    on_input=move |value: String| {
                        query.update(|text| *text = with_excluded::<K>(text, &value));
                        typed.set(value);
                    }/>
            </Field>
        </div>
        <p class="muted text-xs">
            "Everything must match, in any order. In the search box, "<code>"\"two words\""</code>
            " finds a phrase, and "<code>"-live"</code>", "<code>"NOT live"</code>" or "<code>"-ext:mp3"</code>
            " leaves matches out."
        </p>
    }
}
