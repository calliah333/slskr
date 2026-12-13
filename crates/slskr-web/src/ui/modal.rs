//! `Modal`: a dialog over a dimmed backdrop, rendered into `document.body`.

use leptos::ev::{KeyboardEvent, MouseEvent};
use leptos::html::Div;
use leptos::portal::Portal;
use leptos::prelude::*;
use wasm_bindgen::JsCast;

use super::icon::Icon;

// Re-evaluate on Tab because dialog controls can appear or become disabled while open.
fn trap_tab(modal: &web_sys::HtmlElement, event: &KeyboardEvent) {
    let Ok(nodes) = modal.query_selector_all(
        "a[href],button,input,select,textarea,[tabindex],[contenteditable=true]",
    ) else {
        return;
    };
    let mut controls = (0..nodes.length())
        .filter_map(|i| nodes.item(i)?.dyn_into::<web_sys::HtmlElement>().ok())
        .filter(|el| {
            el.tab_index() >= 0 && !el.matches(":disabled").unwrap_or(true) && el.offset_width() > 0
        });
    let Some(first) = controls.next() else {
        event.prevent_default();
        let _ = modal.focus();
        return;
    };
    let last = controls.next_back().unwrap_or_else(|| first.clone());
    let Some(active) = document().active_element() else {
        return;
    };
    let target = if event.shift_key()
        && (active.is_same_node(Some(&first)) || active.is_same_node(Some(modal)))
    {
        last
    } else if !event.shift_key() && active.is_same_node(Some(&last)) {
        first
    } else {
        return;
    };
    event.prevent_default();
    let _ = target.focus();
}

/// A footer button that runs its callback and then closes the modal.
#[derive(Clone, Debug, Default)]
pub struct ModalAction {
    pub content: String,
    /// `Button` variant: `"outline"` (default), `"primary"`, `"destructive"`.
    pub variant: &'static str,
    pub on_click: Option<Callback<()>>,
}

impl ModalAction {
    /// An outline button.
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            variant: "outline",
            on_click: None,
        }
    }

    /// A solid red button (confirming a destructive action).
    pub fn negative(mut self) -> Self {
        self.variant = "destructive";
        self
    }

    /// A solid blue button.
    pub fn primary(mut self) -> Self {
        self.variant = "primary";
        self
    }

    /// Runs `f` when clicked (before the modal closes).
    pub fn on_click(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_click = Some(Callback::new(move |()| f()));
        self
    }
}

/// A modal dialog (`role="dialog"`, `aria-modal`): `.modal-backdrop > .modal` with a
/// header (title, close button), a scrolling body and a footer.
///
/// Open state is controlled by `open` when given, otherwise internal (opened by clicking
/// `trigger`; closed by the close button, a backdrop click, Escape or an action). The body
/// is `content` (a paragraph) or the children; the footer is `actions` or `footer`.
/// `size`: `"sm"` (24rem), default (32rem), `"lg"` (48rem), `"xl"` (64rem).
#[component]
pub fn Modal(
    #[prop(into, optional)] open: Option<Signal<bool>>,
    #[prop(into, optional)] trigger: Option<ViewFn>,
    #[prop(into, optional)] on_close: Option<Callback<()>>,
    #[prop(into)] title: String,
    #[prop(optional)] size: Option<&'static str>,
    #[prop(into, optional)] content: Option<String>,
    #[prop(optional)] actions: Vec<ModalAction>,
    #[prop(optional)] footer: Option<ViewFn>,
    #[prop(into, optional)] class: Option<String>,
    #[prop(optional)] children: Option<ChildrenFn>,
) -> impl IntoView {
    let internal = RwSignal::new(false);
    let is_open = move || open.map_or_else(|| internal.get(), |o| o.get());
    let close = move || {
        internal.set(false);
        if let Some(cb) = on_close {
            cb.run(());
        }
    };
    let trigger_view = trigger.map(|t| {
        t.run()
            .add_any_attr(leptos::ev::on(leptos::ev::click, move |_: MouseEvent| {
                internal.set(true)
            }))
    });
    let parts = StoredValue::new((title, content, actions, footer, children, class));
    let title_id = StoredValue::new(format!("modal-title-{}", next_modal_id()));

    let body = move || {
        let modal_ref = NodeRef::<Div>::new();
        let down_inside = StoredValue::new(false);
        let previous_focus = document()
            .active_element()
            .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok());
        if let Some(body) = document().body() {
            let _ = body.class_list().add_1("modal-open");
        }
        let keyboard = window_event_listener(leptos::ev::keydown, move |ev: KeyboardEvent| {
            let Some(modal) = modal_ref.try_get_untracked().flatten() else {
                return;
            };
            if ev.default_prevented()
                || !document()
                    .active_element()
                    .is_some_and(|el| modal.contains(Some(&el)))
            {
                return;
            }
            if ev.key() == "Tab" {
                trap_tab(&modal, &ev);
            } else if ev.key() == "Escape" {
                close();
            }
        });
        let previous_focus = StoredValue::new_local(previous_focus);
        on_cleanup(move || {
            keyboard.remove();
            if let Some(body) = document().body() {
                let _ = body.class_list().remove_1("modal-open");
            }
            previous_focus.with_value(|el| {
                if let Some(el) = el {
                    let _ = el.focus();
                }
            });
        });
        // Focus the dialog itself so Escape and Tab start inside it.
        request_animation_frame(move || {
            if let Some(modal) = modal_ref.try_get_untracked().flatten() {
                let already_inside = document()
                    .active_element()
                    .is_some_and(|a| modal.contains(Some(&a)));
                if !already_inside {
                    let _ = modal.focus();
                }
            }
        });
        let inside = move |ev: &MouseEvent| {
            let target = ev.target().and_then(|t| t.dyn_into::<web_sys::Node>().ok());
            match (modal_ref.try_get_untracked().flatten(), target) {
                (Some(modal), Some(node)) => modal.contains(Some(&node)),
                _ => false,
            }
        };
        let on_mouse_down = move |ev: MouseEvent| down_inside.set_value(inside(&ev));
        let on_backdrop_click = move |ev: MouseEvent| {
            let started_inside = down_inside.get_value();
            down_inside.set_value(false);
            if !started_inside && !inside(&ev) {
                close();
            }
        };
        let (title, content, actions, footer, children, class) = parts.get_value();
        let classes = format!(
            "modal{}{}",
            size.map_or_default(|s| format!(" modal--{s}")),
            class.map_or_default(|c| format!(" {c}"))
        );
        let body_view = match children {
            Some(children) => children().into_any(),
            None => content.map(|c| view! { <p>{c}</p> }).into_any(),
        };
        let footer_view = if actions.is_empty() {
            footer.map(|f| view! { <div class="modal__footer">{f.run()}</div> }.into_any())
        } else {
            let buttons = actions
                .into_iter()
                .map(|action| {
                    let callback = action.on_click;
                    view! {
                        <button type="button" class=format!("btn btn--{}", action.variant)
                            on:click=move |_| {
                                if let Some(cb) = callback {
                                    cb.run(());
                                }
                                close();
                            }>
                            {action.content}
                        </button>
                    }
                })
                .collect_view();
            Some(view! { <div class="modal__footer">{buttons}</div> }.into_any())
        };
        view! {
            <div class="modal-backdrop" on:mousedown=on_mouse_down on:click=on_backdrop_click>
                <div class=classes node_ref=modal_ref role="dialog" aria-modal="true"
                    aria-labelledby=title_id.get_value() tabindex="-1">
                    <div class="modal__header">
                        <div>
                            <h2 class="modal__title" id=title_id.get_value()>{title}</h2>
                        </div>
                        <button type="button" class="btn btn--ghost btn--icon btn--sm modal__close"
                            aria-label="Close" title="Close" on:click=move |_| close()>
                            <Icon name="x"/>
                        </button>
                    </div>
                    <div class="modal__body">{body_view}</div>
                    {footer_view}
                </div>
            </div>
        }
    };

    view! {
        {trigger_view}
        <Show when=is_open>
            <Portal>{body()}</Portal>
        </Show>
    }
}

fn next_modal_id() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
