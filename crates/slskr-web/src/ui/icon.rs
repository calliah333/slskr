//! `Icon`: inline SVG line icons from a curated set of [lucide](https://lucide.dev) icons
//! (ISC license, reproduced in `icon_data.rs`). The markup lives in `icon_data.rs`.
//!
//! Names are lucide's (`"folder-open"`, `"trash-2"`). An unknown name renders
//! `circle-help` and logs a warning in debug builds. To add an icon, copy the inner markup
//! of `lucide-static/icons/<name>.svg` into `ICONS` keeping it sorted.

use leptos::prelude::*;

use super::icon_data::ICONS;

/// The inner SVG markup of a named lucide icon, if known.
pub fn icon_markup(name: &str) -> Option<&'static str> {
    ICONS
        .binary_search_by(|(known, _)| (*known).cmp(name))
        .ok()
        .map(|index| ICONS[index].1)
}

/// An inline SVG icon: `<svg class="icon icon--{size}">`, `1rem` square by default and
/// drawn in `currentColor`.
///
/// Decorative (`aria-hidden`) unless `label` is given, which makes it an `img` with that
/// accessible name. Icon-only buttons should put the label on the button instead.
#[component]
pub fn Icon(
    /// lucide icon name, e.g. `"folder-open"`.
    #[prop(into)]
    name: Signal<String>,
    /// `"xs"` (12px), `"sm"` (14px), `"lg"` (20px), `"xl"` (24px) or `"2xl"` (32px).
    #[prop(optional)]
    size: Option<&'static str>,
    /// Rotate continuously (loaders).
    #[prop(into, optional)]
    spin: Signal<bool>,
    /// Extra classes, e.g. `text-success`.
    #[prop(into, optional)]
    class: Signal<String>,
    /// Accessible name; without it the icon is hidden from assistive technology.
    #[prop(into, optional)]
    label: Option<String>,
) -> impl IntoView {
    let classes = move || {
        let mut classes = String::from("icon");
        if let Some(size) = size {
            classes.push_str(" icon--");
            classes.push_str(size);
        }
        if spin.get() {
            classes.push_str(" icon--spin");
        }
        class.with(|extra| {
            if !extra.is_empty() {
                classes.push(' ');
                classes.push_str(extra);
            }
        });
        classes
    };
    let markup = move || {
        name.with(|name| {
            icon_markup(name).unwrap_or_else(|| {
                #[cfg(debug_assertions)]
                leptos::logging::warn!("unknown icon {name:?}");
                icon_markup("circle-help").unwrap_or_default()
            })
        })
    };
    let hidden = label.is_none().then_some("true");
    let role = label.is_some().then_some("img");
    view! {
        <svg
            class=classes
            xmlns="http://www.w3.org/2000/svg"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden=hidden
            role=role
            aria-label=label
            focusable="false"
            inner_html=markup
        ></svg>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_are_sorted_and_found() {
        assert!(ICONS.is_sorted_by(|a, b| a.0 < b.0));
        assert!(icon_markup("folder-open").is_some());
        assert!(icon_markup("no-such-icon").is_none());
    }
}
