//! The syntax the search of the transfer lists ([`crate::transfer_query`]) and the filter
//! of search results share: words, `"phrases"`, `key:value` terms, and `-` or `NOT` before
//! a term to leave its matches out. Each has its own keys.

/// The keys a search knows.
pub trait QueryKeys: Copy + PartialEq + Send + Sync + 'static {
    /// How each key is written, before a colon; a key's first name is the one written back.
    const NAMES: &'static [(&'static str, Self)];

    /// Whether the key can have `value` (lower case, without surrounding spaces, not empty).
    fn accepts(self, value: &str) -> bool;

    fn name(self) -> &'static str {
        Self::NAMES
            .iter()
            .find(|(_, key)| *key == self)
            .map_or("", |(name, _)| name)
    }
}

/// One term as written.
pub struct Token<'a, K> {
    /// All of it.
    raw: &'a str,
    /// What follows the `-` or `NOT`.
    body: &'a str,
    pub negated: bool,
    pub key: Option<K>,
    /// Without its quotation marks; empty while the term is still being typed.
    pub value: &'a str,
    pub quoted: bool,
    /// Its quotation mark has no partner.
    unclosed: bool,
}

impl<K> Token<'_, K> {
    fn closed(&self, text: &str) -> String {
        format!("{text}{}", if self.unclosed { "\"" } else { "" })
    }

    /// Whether this is the bare word `flag`.
    fn is_flag(&self, flag: &str) -> bool {
        !self.negated && self.raw.eq_ignore_ascii_case(flag)
    }
}

pub fn tokens<K: QueryKeys>(text: &str) -> Vec<Token<'_, K>> {
    let mut tokens = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let start = rest;
        let mut negated = false;
        // In capitals only, and as a word of its own: "not" is common in titles.
        if let Some(after) = rest.strip_prefix("NOT")
            && !after.starts_with(|c: char| !c.is_whitespace())
        {
            negated = true;
            rest = after.trim_start();
        }
        // A dash on its own is text, as in "Artist - Album".
        if let Some(after) = rest.strip_prefix('-')
            && after.starts_with(|c: char| !c.is_whitespace())
        {
            negated = true;
            rest = after;
        }
        let body = rest;
        let key = K::NAMES.iter().find(|(name, _)| {
            rest.get(..name.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
                && rest[name.len()..].starts_with(':')
        });
        if let Some((name, _)) = key {
            rest = &rest[name.len() + 1..];
        }
        let mut unclosed = false;
        let quoted = rest.strip_prefix('"');
        let value;
        if let Some(text) = quoted {
            let end = text.find('"');
            unclosed = end.is_none();
            value = &text[..end.unwrap_or(text.len())];
            rest = end.map_or("", |end| &text[end + 1..]);
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            (value, rest) = rest.split_at(end);
        }
        tokens.push(Token {
            raw: &start[..start.len() - rest.len()],
            body: &body[..body.len() - rest.len()],
            negated,
            key: key.map(|(_, key)| *key),
            value,
            quoted: quoted.is_some(),
            unclosed,
        });
        rest = rest.trim_start();
    }
    tokens
}

/// The value of the first `key:value` term in `text`, as written.
pub fn query_value<K: QueryKeys>(text: &str, key: K) -> &str {
    tokens(text)
        .iter()
        .find(|token| token.key == Some(key) && !token.negated)
        .map_or("", |token| token.value)
}

/// `text` with the terms `replaced` picks exchanged for `terms`, where the first one was or
/// at the end, and the rest as it was.
fn replace<K: QueryKeys>(
    text: &str,
    replaced: impl Fn(&Token<'_, K>) -> bool,
    terms: Vec<String>,
) -> String {
    let mut terms = Some(terms);
    let mut parts = Vec::new();
    for token in tokens(text) {
        if replaced(&token) {
            parts.extend(terms.take().into_iter().flatten());
        } else {
            parts.push(token.closed(token.raw));
        }
    }
    parts.extend(terms.into_iter().flatten());
    parts.join(" ")
}

/// `text` with its `key:` term set to `value` (left out when empty), and the rest as it was.
pub fn with_query_value<K: QueryKeys>(text: &str, key: K, value: &str) -> String {
    let value = value.replace('"', "");
    let term = (!value.is_empty()).then(|| {
        if value.contains(char::is_whitespace) {
            format!("{}:\"{value}\"", key.name())
        } else {
            format!("{}:{value}", key.name())
        }
    });
    replace::<K>(
        text,
        |token| token.key == Some(key) && !token.negated,
        term.into_iter().collect(),
    )
}

/// The terms of `text` whose matches are left out, without their `-` or `NOT`.
pub fn excluded<K: QueryKeys>(text: &str) -> String {
    let tokens = tokens::<K>(text);
    let excluded = tokens
        .iter()
        .filter(|token| token.negated && !token.body.is_empty());
    let terms = excluded.map(|token| token.closed(token.body));
    terms.collect::<Vec<_>>().join(" ")
}

/// The terms of `text`, each made one whose matches are left out.
fn negate<K: QueryKeys>(text: &str) -> Vec<String> {
    tokens::<K>(text)
        .iter()
        .filter(|token| !token.body.is_empty())
        .map(|token| format!("-{}", token.closed(token.body)))
        .collect()
}

/// `text` leaving out the matches of the terms in `excluded`, and of no others.
pub fn with_excluded<K: QueryKeys>(text: &str, excluded: &str) -> String {
    replace::<K>(text, |token| token.negated, negate::<K>(excluded))
}

/// Whether two texts for [`with_excluded`] leave out the same.
pub fn same_excluded<K: QueryKeys>(a: &str, b: &str) -> bool {
    negate::<K>(a) == negate::<K>(b)
}

/// The first of `flags` (bare words with a meaning) in `text`, or "".
pub fn query_flag<K: QueryKeys>(text: &str, flags: &[&'static str]) -> &'static str {
    let tokens = tokens::<K>(text);
    let mut found = flags
        .iter()
        .filter(|flag| tokens.iter().any(|token| token.is_flag(flag)));
    found.next().copied().unwrap_or_default()
}

/// `text` with `chosen` (none when empty) in place of any of `flags`.
pub fn with_query_flag<K: QueryKeys>(text: &str, flags: &[&'static str], chosen: &str) -> String {
    let chosen = (!chosen.is_empty()).then(|| chosen.to_owned());
    replace::<K>(
        text,
        |token| flags.iter().any(|flag| token.is_flag(flag)),
        chosen.into_iter().collect(),
    )
}
