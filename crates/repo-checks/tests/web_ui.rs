//! Design-system rules for `crates/slskr-web`: colours come from the tokens in `app.css`,
//! layout from classes, icon-only buttons are named, and no CSS class goes unused.

use std::collections::BTreeSet;

use repo_checks::{check, files, read, rel, root};

const WEB_SRC: &str = "crates/slskr-web/src";
const CSS: &str = "crates/slskr-web/assets/static/css";
/// Generated icon markup (lucide), not hand-written UI.
const ICON_DATA: &str = "icon_data.rs";

fn ui_sources() -> Vec<std::path::PathBuf> {
    files(WEB_SRC, ".rs")
        .into_iter()
        .filter(|p| !p.ends_with(ICON_DATA))
        .collect()
}

/// `#rgb`, `#rrggbb` and friends: `#` and 3, 4, 6 or 8 hex digits not followed by a word
/// character.
fn hex_colours(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut found = Vec::new();
    for (i, _) in line.match_indices('#') {
        let digits = bytes[i + 1..]
            .iter()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        let next = bytes.get(i + 1 + digits).copied().unwrap_or(b' ');
        let word = next.is_ascii_alphanumeric() || next == b'_' || next == b'-';
        if matches!(digits, 3 | 4 | 6 | 8) && !word {
            found.push(line[i..i + 1 + digits].to_owned());
        }
    }
    found
}

/// Colour functions whose arguments use no token (`var(--…)`).
fn literal_colour_functions(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    for function in ["rgb(", "rgba(", "hsl(", "hsla(", "oklch(", "color-mix("] {
        for (i, _) in line.match_indices(function) {
            let before = line[..i].chars().last();
            if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-') {
                continue;
            }
            let args = &line[i + function.len()..];
            let args = &args[..args.find(')').unwrap_or(args.len())];
            if !args.contains("var(--") {
                found.push(format!("{function}{args})"));
            }
        }
    }
    found
}

/// Raw colours belong in the `app.css` tokens only. Components and page styles use a
/// class or `hsl(var(--token))`, so both themes keep working.
#[test]
fn colours_come_from_tokens() {
    let mut violations = Vec::new();
    let page_css = files(&format!("{CSS}/pages"), ".css");
    for path in ui_sources().iter().chain(&page_css) {
        for (n, line) in read(path).lines().enumerate() {
            let line_no_comment = line.split("//").next().unwrap_or(line);
            for colour in hex_colours(line_no_comment)
                .into_iter()
                .chain(literal_colour_functions(line))
            {
                violations.push(format!("{}:{}: {colour}", rel(path), n + 1));
            }
        }
    }
    check(
        "Use a class or a token from app.css (hsl(var(--primary))) instead of a raw colour.",
        violations,
    );
}

/// Inline styles are for computed values only (`style:width=move || …`,
/// `style=format!(…)`); fixed layout goes in a class.
#[test]
fn no_fixed_inline_styles() {
    let mut violations = Vec::new();
    for path in ui_sources() {
        for (n, line) in read(&path).lines().enumerate() {
            if line.contains("style=\"") || line.contains("style:") && line.contains("=\"") {
                let static_prop = line.match_indices("style:").any(|(i, _)| {
                    line[i..]
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .contains("=\"")
                });
                if line.contains("style=\"") || static_prop {
                    violations.push(format!("{}:{}: {}", rel(&path), n + 1, line.trim()));
                }
            }
        }
    }
    check(
        "Move fixed inline styles into a class (app.css or the page's CSS file).",
        violations,
    );
}

/// The `view!` element starting at `start` (`<Button` or `<button`), up to its end:
/// `/>` for a self-closing component, otherwise the matching close tag.
fn element<'a>(text: &'a str, start: usize, close: &str) -> &'a str {
    let rest = &text[start..];
    let self_closing = rest.find("/>");
    let closing = rest.find(close);
    let next_open = rest[1..].find('<').map(|i| i + 1);
    let end = match (self_closing, closing) {
        // A self-closing tag ends before any child element opens.
        (Some(s), _) if next_open.is_none_or(|o| s < o) => s + 2,
        (_, Some(c)) => c + close.len(),
        (Some(s), None) => s + 2,
        (None, None) => rest.len(),
    };
    &rest[..end]
}

/// Icon-only buttons need an accessible name: `label` on `Button` (it sets `aria-label`
/// and `title`), `aria-label` on a raw `<button class="… btn--icon">`.
#[test]
fn icon_only_buttons_are_named() {
    let mut violations = Vec::new();
    for path in ui_sources() {
        let text = read(&path);
        let line_of = |i: usize| text[..i].lines().count();
        for (i, _) in text.match_indices("<Button") {
            let el = element(&text, i, "</Button>");
            let self_closing = el.ends_with("/>");
            if self_closing
                && el.contains("icon=")
                && !el.contains("text=")
                && !el.contains("label=")
            {
                violations.push(format!(
                    "{}:{}: <Button icon=…/> without label",
                    rel(&path),
                    line_of(i)
                ));
            }
        }
        for (i, _) in text.match_indices("<button") {
            let el = element(&text, i, "</button>");
            if el.contains("btn--icon") && !el.contains("aria-label") {
                violations.push(format!(
                    "{}:{}: btn--icon without aria-label",
                    rel(&path),
                    line_of(i)
                ));
            }
        }
    }
    check(
        "Give icon-only buttons a name: Button label=\"…\" or aria-label.",
        violations,
    );
}

/// Class names a stylesheet defines (`.name` in selectors).
fn css_classes(css: &str) -> BTreeSet<String> {
    let mut text = String::new();
    // Drop comments.
    let mut rest = css;
    while let Some(i) = rest.find("/*") {
        text.push_str(&rest[..i]);
        rest = rest[i..].find("*/").map_or("", |j| &rest[i + j + 2..]);
    }
    text.push_str(rest);
    let mut classes = BTreeSet::new();
    // Selectors are the text before each `{`, after the previous `{`, `}` or `;`.
    for block in text.split('{') {
        let selector = block.rsplit(['}', ';']).next().unwrap_or("");
        if selector.trim_start().starts_with('@') {
            continue;
        }
        let bytes = selector.as_bytes();
        for (i, _) in selector.match_indices('.') {
            let prev = i.checked_sub(1).map(|p| bytes[p]);
            if prev.is_some_and(|b| b.is_ascii_digit()) {
                continue; // a number such as 0.5
            }
            let name: String = selector[i + 1..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if name.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                classes.insert(name);
            }
        }
    }
    classes
}

/// Every class a stylesheet defines is used by the UI: written out in a component or
/// `index.html`, or built from a prefix such as `format!("btn--{variant}")`. Delete styles
/// nothing uses; add them back when something does.
#[test]
fn css_classes_are_used() {
    let mut sources: Vec<String> = ui_sources().iter().map(|p| read(p)).collect();
    sources.push(read(&root().join("crates/slskr-web/index.html")));
    let mut words = BTreeSet::new();
    let mut prefixes = BTreeSet::new();
    for text in &sources {
        let mut word = String::new();
        for c in text.chars().chain(std::iter::once(' ')) {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                word.push(c);
            } else {
                if c == '{' && word.ends_with('-') {
                    prefixes.insert(word.clone());
                }
                if !word.is_empty() {
                    words.insert(std::mem::take(&mut word));
                }
            }
        }
    }
    let mut violations = Vec::new();
    for path in files(CSS, ".css") {
        for class in css_classes(&read(&path)) {
            let used =
                words.contains(&class) || prefixes.iter().any(|p| class.starts_with(p.as_str()));
            if !used {
                violations.push(format!("{}: .{class}", rel(&path)));
            }
        }
    }
    check(
        "Delete CSS classes nothing in crates/slskr-web uses.",
        violations,
    );
}

#[test]
fn detectors_work() {
    assert_eq!(hex_colours("color: #fff; x: #1a2b3c"), ["#fff", "#1a2b3c"]);
    assert!(hex_colours("href=\"#section\" #[derive]").is_empty());
    assert_eq!(literal_colour_functions("color: rgb(0 0 0)").len(), 1);
    assert!(literal_colour_functions("color: hsl(var(--primary) / 0.5)").is_empty());
    assert!(literal_colour_functions("color: hsl(25 var(--nick-s) var(--nick-l))").is_empty());
    let classes = css_classes(".a, .b:hover > .c-d { x: 0.5rem } @media (x) { .e { } }");
    assert_eq!(
        classes.into_iter().collect::<Vec<_>>(),
        ["a", "b", "c-d", "e"]
    );
    let text = "<Button icon=\"x\" on_click=cb/> <Button icon=\"y\" label=\"Y\"/>";
    assert!(element(text, 0, "</Button>").ends_with("/>"));
}

/// The clipboard is reached through `services::clipboard` only: the Clipboard API is
/// missing over plain HTTP (how slskr is usually opened on a LAN), and that module falls
/// back to a selection copy. Every UI change that copied text rebuilt that fallback.
#[test]
fn clipboard_goes_through_one_module() {
    const HELPER: &str = "services/clipboard.rs";
    let mut violations = Vec::new();
    for path in ui_sources().iter().filter(|p| !p.ends_with(HELPER)) {
        for (n, line) in read(path).lines().enumerate() {
            if ["clipboard()", "write_text(", "exec_command(", "execCommand"]
                .iter()
                .any(|call| line.contains(call))
            {
                violations.push(format!("{}:{}: {}", rel(path), n + 1, line.trim()));
            }
        }
    }
    check(
        "Copy text with services::clipboard::copy (or copy_and_forget).",
        violations,
    );
}
