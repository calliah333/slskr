//! Copying text to the clipboard. The only place the UI touches the clipboard (a
//! repo-checks test keeps it that way).
//!
//! The Clipboard API exists only in secure contexts (HTTPS or localhost), and slskr is
//! usually opened over plain HTTP on the LAN, where `navigator.clipboard` is `undefined`
//! and calling it throws. There the text goes through a selected text area and
//! `document.execCommand("copy")` instead.

use std::future::Future;

use wasm_bindgen::{JsCast, JsValue};

/// Copies `text`; the future resolves to whether it worked. Call it from the click handler
/// itself: the copy starts before this returns, while the browser still counts the click as
/// a user gesture. Callers that do not need the result can [`copy_and_forget`].
pub fn copy(text: &str) -> impl Future<Output = bool> + 'static {
    let promise = web_sys::window()
        .filter(web_sys::Window::is_secure_context)
        .and_then(|window| {
            js_sys::Reflect::get(&window.navigator(), &JsValue::from_str("clipboard")).ok()
        })
        .filter(|clipboard| !clipboard.is_undefined() && !clipboard.is_null())
        .map(|clipboard| {
            clipboard
                .unchecked_into::<web_sys::Clipboard>()
                .write_text(text)
        });
    let copied = promise.is_none() && copy_with_selection(text);
    async move {
        match promise {
            Some(promise) => wasm_bindgen_futures::JsFuture::from(promise).await.is_ok(),
            None => copied,
        }
    }
}

/// [`copy`] without waiting for the result.
pub fn copy_and_forget(text: &str) {
    let copied = copy(text);
    leptos::task::spawn_local(async move {
        copied.await;
    });
}

/// `document.execCommand("copy")` on a temporary, visually hidden text area.
fn copy_with_selection(text: &str) -> bool {
    let Some(document) = web_sys::window().and_then(|w| w.document()) else {
        return false;
    };
    let (Some(body), Ok(area)) = (document.body(), document.create_element("textarea")) else {
        return false;
    };
    let area = area.unchecked_into::<web_sys::HtmlTextAreaElement>();
    let focused = document.active_element();
    area.set_value(text);
    area.set_class_name("sr-only");
    // Read-only keeps phones from opening the keyboard or zooming in on focus.
    area.set_read_only(true);
    let _ = area.set_attribute("aria-hidden", "true");
    let _ = body.append_with_node_1(&area);
    let _ = area.focus();
    area.select();
    // iOS Safari ignores `select()` alone.
    let _ = area.set_selection_range(0, text.encode_utf16().count() as u32);
    let copied = document
        .unchecked_ref::<web_sys::HtmlDocument>()
        .exec_command("copy")
        .unwrap_or(false);
    area.remove();
    if let Some(element) = focused.and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok()) {
        let _ = element.focus();
    }
    copied
}
