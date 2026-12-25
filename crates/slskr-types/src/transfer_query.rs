//! The search text of the transfer lists (`query=` on the list routes, documented in
//! `docs/API.md`), in the syntax of [`crate::query`]. The daemon applies it in SQL and the web UI to the rows live events bring, so both read it here.

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;

use crate::{
    query::{QueryKeys, tokens},
    transfers::Transfer,
};

/// The keys of `key:value` terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryKey {
    User,
    Folder,
    File,
    Extension,
    Error,
    MinSize,
    MaxSize,
    Newer,
    Older,
}

impl QueryKeys for QueryKey {
    const NAMES: &'static [(&'static str, Self)] = &[
        ("user", Self::User),
        ("folder", Self::Folder),
        ("file", Self::File),
        ("ext", Self::Extension),
        ("error", Self::Error),
        ("minsize", Self::MinSize),
        ("maxsize", Self::MaxSize),
        ("newer", Self::Newer),
        ("older", Self::Older),
    ];

    fn accepts(self, value: &str) -> bool {
        self.test(value).is_some()
    }
}

impl QueryKey {
    /// What the term tests, or `None` for a value (in lower case) the key cannot have.
    pub fn test(self, value: &str) -> Option<QueryTest> {
        let text = |scope| Some(QueryTest::Text(scope, value.to_owned()));
        match self {
            Self::User => text(TextScope::User),
            Self::Folder => text(TextScope::Folder),
            Self::File => text(TextScope::File),
            Self::Error => text(TextScope::Error),
            Self::Extension => {
                let extensions = value
                    .split([',', ' '])
                    .map(|extension| extension.trim_start_matches('.'))
                    .filter(|extension| !extension.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                (!extensions.is_empty()).then_some(QueryTest::Extension(extensions))
            }
            Self::MinSize => parse_size(value).map(QueryTest::MinSize),
            Self::MaxSize => parse_size(value).map(QueryTest::MaxSize),
            Self::Newer => parse_age(value).map(QueryTest::Newer),
            Self::Older => parse_age(value).map(QueryTest::Older),
        }
    }
}

/// Which text of a transfer a term looks in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextScope {
    /// The user name or the whole path.
    Any,
    User,
    /// The path up to and including its last separator.
    Folder,
    /// The path after its last separator.
    File,
    Error,
}

/// One condition. Text is in lower case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryTest {
    /// The text contains this.
    Text(TextScope, String),
    /// The file name ends with a dot and one of these.
    Extension(Vec<String>),
    /// At least this many bytes.
    MinSize(u64),
    /// At most this many bytes.
    MaxSize(u64),
    /// Ended (or, while active, was requested) at most this long ago.
    Newer(SignedDuration),
    /// Ended (or, while active, was requested) longer ago than this.
    Older(SignedDuration),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryTerm {
    /// The transfer must not pass the test.
    pub negated: bool,
    pub test: QueryTest,
}

/// A parsed search text: a transfer must meet every term.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub struct TransferQuery {
    pub terms: Vec<QueryTerm>,
}

impl From<&str> for TransferQuery {
    fn from(text: &str) -> Self {
        Self::parse(text)
    }
}

impl From<String> for TransferQuery {
    fn from(text: String) -> Self {
        Self::parse(&text)
    }
}

impl TransferQuery {
    /// Reads any text: a term without a value (still being typed) is left out, and one whose
    /// value its key cannot have is searched for as it is written.
    pub fn parse(text: &str) -> Self {
        let terms = tokens::<QueryKey>(text)
            .into_iter()
            .filter_map(|token| {
                let value = token.value.trim().to_lowercase();
                if value.is_empty() {
                    return None;
                }
                let test = match token.key {
                    None => QueryTest::Text(TextScope::Any, value),
                    Some(key) => key.test(&value).unwrap_or_else(|| {
                        QueryTest::Text(TextScope::Any, format!("{}:{value}", key.name()))
                    }),
                };
                Some(QueryTerm {
                    negated: token.negated,
                    test,
                })
            })
            .collect();
        Self { terms }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// Whether the result changes as time passes.
    pub fn has_age(&self) -> bool {
        self.terms
            .iter()
            .any(|term| matches!(term.test, QueryTest::Newer(_) | QueryTest::Older(_)))
    }

    pub fn matches(&self, item: &Searchable, now: Timestamp) -> bool {
        self.terms
            .iter()
            .all(|term| item.passes(&term.test, now) != term.negated)
    }
}

/// The moment `age` before `now`.
pub fn age_cutoff(now: Timestamp, age: SignedDuration) -> Timestamp {
    now.checked_sub(age).unwrap_or(Timestamp::MIN)
}

/// Splits `10mb` into its number and unit.
fn number_and_unit(value: &str) -> Option<(f64, &str)> {
    let end = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(end);
    Some((number.parse().ok()?, unit.trim()))
}

/// Bytes, or KB, MB, GB or TB (of 1024): `500`, `10mb`, `1.5 g`.
fn parse_size(value: &str) -> Option<u64> {
    let (number, unit) = number_and_unit(value)?;
    let power = match unit {
        "" | "b" => 0,
        "k" | "kb" => 1,
        "m" | "mb" => 2,
        "g" | "gb" => 3,
        "t" | "tb" => 4,
        _ => return None,
    };
    Some((number * 1024f64.powi(power)).round() as u64)
}

/// Hours, days, weeks, months (30 days) or years (365 days), up to a century: `12h`, `7d`.
fn parse_age(value: &str) -> Option<SignedDuration> {
    let (number, unit) = number_and_unit(value)?;
    let hours = match unit {
        "h" => 1.0,
        "d" => 24.0,
        "w" => 24.0 * 7.0,
        "m" => 24.0 * 30.0,
        "y" => 24.0 * 365.0,
        _ => return None,
    } * number;
    (hours <= 24.0 * 36_500.0).then(|| SignedDuration::from_secs((hours * 3_600.0) as i64))
}

/// What a query looks at in one transfer, with the text in lower case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Searchable {
    username: String,
    path: String,
    /// Where the file name starts in `path`.
    name: usize,
    error: String,
    size: u64,
    time: Option<Timestamp>,
}

impl Searchable {
    /// A file of a user, without an error or a time.
    pub fn file(username: &str, filename: &str, size: u64) -> Self {
        let path = filename.to_lowercase();
        Self {
            username: username.to_lowercase(),
            name: path.rfind(['/', '\\']).map_or(0, |separator| separator + 1),
            path,
            error: String::new(),
            size,
            time: None,
        }
    }

    pub fn new(transfer: &Transfer) -> Self {
        Self {
            error: transfer.error.as_deref().unwrap_or_default().to_lowercase(),
            time: if transfer.state.is_complete() {
                transfer.ended_at
            } else {
                Some(transfer.requested_at)
            },
            ..Self::file(&transfer.username, &transfer.filename, transfer.size)
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn passes(&self, test: &QueryTest, now: Timestamp) -> bool {
        let (folder, name) = self.path.split_at(self.name);
        match test {
            QueryTest::Text(TextScope::Any, text) => {
                self.username.contains(text) || self.path.contains(text)
            }
            QueryTest::Text(TextScope::User, text) => self.username.contains(text),
            QueryTest::Text(TextScope::Folder, text) => folder.contains(text),
            QueryTest::Text(TextScope::File, text) => name.contains(text),
            QueryTest::Text(TextScope::Error, text) => self.error.contains(text),
            QueryTest::Extension(extensions) => extensions.iter().any(|extension| {
                name.strip_suffix(extension.as_str())
                    .is_some_and(|stem| stem.ends_with('.'))
            }),
            QueryTest::MinSize(size) => self.size >= *size,
            QueryTest::MaxSize(size) => self.size <= *size,
            QueryTest::Newer(age) => self.time.is_some_and(|time| time >= age_cutoff(now, *age)),
            QueryTest::Older(age) => self.time.is_some_and(|time| time < age_cutoff(now, *age)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::*;

    fn terms(text: &str) -> Vec<(bool, QueryTest)> {
        TransferQuery::parse(text)
            .terms
            .into_iter()
            .map(|term| (term.negated, term.test))
            .collect()
    }

    fn any(text: &str) -> QueryTest {
        QueryTest::Text(TextScope::Any, text.into())
    }

    #[test]
    fn reads_words_phrases_and_exclusions() {
        assert_eq!(
            terms("  Artist - \"The Album\"  -live -\"b side\" 12\" "),
            [
                (false, any("artist")),
                (false, any("-")),
                (false, any("the album")),
                (true, any("live")),
                (true, any("b side")),
                (false, any("12\"")),
            ]
        );
        // Quotation marks turn keys and dashes into text; the last one may be missing.
        assert_eq!(
            terms("\"user:bob\" \"-x y"),
            [(false, any("user:bob")), (false, any("-x y"))]
        );
        assert!(TransferQuery::parse(" \t").is_empty());
        // NOT excludes the next term, in capitals only.
        assert_eq!(
            terms("a NOT live not NOTE NOT \"b c\" NOT ext:mp3 NOT"),
            [
                (false, any("a")),
                (true, any("live")),
                (false, any("not")),
                (false, any("note")),
                (true, any("b c")),
                (true, QueryTest::Extension(vec!["mp3".into()])),
            ]
        );
    }

    #[test]
    fn reads_keys_and_skips_unfinished_ones() {
        assert_eq!(
            terms("User:Bob folder:\"My Music\" -file:cover ext:.FLAC,mp3 error:banned"),
            [
                (false, QueryTest::Text(TextScope::User, "bob".into())),
                (false, QueryTest::Text(TextScope::Folder, "my music".into())),
                (true, QueryTest::Text(TextScope::File, "cover".into())),
                (
                    false,
                    QueryTest::Extension(vec!["flac".into(), "mp3".into()])
                ),
                (false, QueryTest::Text(TextScope::Error, "banned".into())),
            ]
        );
        assert_eq!(
            terms("minsize:1.5kb maxsize:\"2 GB\" newer:7d older:12h"),
            [
                (false, QueryTest::MinSize(1_536)),
                (false, QueryTest::MaxSize(2 << 30)),
                (false, QueryTest::Newer(SignedDuration::from_hours(168))),
                (false, QueryTest::Older(SignedDuration::from_hours(12))),
            ]
        );
        assert!(TransferQuery::parse("user: minsize:\"\"").is_empty());
        // Not a value of the key, and not a key.
        assert_eq!(
            terms("newer:soon minsize:9zb older:900y http://x"),
            [
                (false, any("newer:soon")),
                (false, any("minsize:9zb")),
                (false, any("older:900y")),
                (false, any("http://x")),
            ]
        );
    }

    #[test]
    fn matches_every_term() {
        let now: Timestamp = "2026-12-24T12:00:00Z".parse().unwrap();
        let transfer: Transfer = serde_json::from_value(serde_json::json!({
            "id": "1",
            "username": "Bob",
            "direction": "upload",
            "filename": "Music\\Кино\\01 Song.flac",
            "size": 2048,
            "state": "errored",
            "error": "Connection reset",
            "requested_at": "2026-11-01T00:00:00Z",
            "ended_at": "2026-12-20T12:00:00Z",
        }))
        .unwrap();
        let item = Searchable::new(&transfer);
        for (text, expected) in [
            ("", true),
            ("song BOB кино", true),
            ("song alice", false),
            ("song -bob", false),
            ("song -alice", true),
            ("song NOT bob", false),
            ("song NOT user:alice", true),
            ("\"01 song\"", true),
            ("\"song 01\"", false),
            ("user:bob", true),
            ("user:music", false),
            ("folder:music\\", true),
            ("folder:song", false),
            ("file:song", true),
            ("file:кино", false),
            ("ext:mp3,flac", true),
            ("ext:lac", false),
            ("error:reset", true),
            ("-error:reset", false),
            ("minsize:2kb maxsize:2kb", true),
            ("minsize:2049", false),
            ("newer:4d", true),
            ("newer:3d", false),
            ("older:3d", true),
            ("older:4d", false),
        ] {
            let query = TransferQuery::parse(text);
            assert_eq!(query.matches(&item, now), expected, "{text}");
        }
    }

    #[test]
    fn values_are_read_and_replaced_in_place() {
        let text = "flac user:Bob -live";
        assert_eq!(query_value(text, QueryKey::User), "Bob");
        assert_eq!(query_value(text, QueryKey::File), "");
        assert_eq!(query_value("-user:bob", QueryKey::User), "");
        let set = |text: &str, value| with_query_value(text, QueryKey::User, value);
        assert_eq!(set(text, "al b"), "flac user:\"al b\" -live");
        assert_eq!(set(text, ""), "flac -live");
        assert_eq!(set("user:a user:b", "c"), "user:c");
        assert_eq!(set("\"open phrase", "x"), "\"open phrase\" user:x");
        // A space typed after a word survives, so that a second word can follow.
        assert_eq!(query_value(&set("", "al "), QueryKey::User), "al ");
        assert!(QueryKey::MinSize.accepts("10 mb") && !QueryKey::MinSize.accepts("big"));
    }

    #[test]
    fn exclusions_and_flags_are_read_and_replaced() {
        let text = "flac -live NOT \"b side\" -ext:mp3 x";
        assert_eq!(excluded::<QueryKey>(text), "live \"b side\" ext:mp3");
        let set = |text: &str, value| with_excluded::<QueryKey>(text, value);
        assert_eq!(
            set(text, "demo -remix \"a b"),
            "flac -demo -remix -\"a b\" x"
        );
        assert_eq!(set(text, ""), "flac x");
        assert_eq!(set("flac", "live "), "flac -live");
        assert!(same_excluded::<QueryKey>("live ", "live"));
        assert!(!same_excluded::<QueryKey>("live b", "live"));

        const FLAGS: &[&str] = &["islossless", "islossy"];
        let flag = |text| query_flag::<QueryKey>(text, FLAGS);
        assert_eq!(flag("a IsLossy"), "islossy");
        assert_eq!(flag("-islossy \"islossless\""), "");
        let set = |text, chosen| with_query_flag::<QueryKey>(text, FLAGS, chosen);
        assert_eq!(set("a islossy b", "islossless"), "a islossless b");
        assert_eq!(set("a islossy", ""), "a");
    }
}
