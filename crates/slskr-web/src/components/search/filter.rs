//! The filter of search results: one text in the syntax of `slskr_types::query`, applied in
//! the browser to the files that arrived.

use leptos::prelude::*;
use slskr_types::{
    query::{QueryKeys, query_flag, tokens, with_query_flag},
    transfer_query::{QueryKey, QueryTest, Searchable},
    users,
};

use crate::{
    components::query_fields::{QueryField, QueryFields, SIZE_HINT, field},
    ui::form::{Field, Select},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResultKey {
    /// A key the transfer lists have too.
    Common(QueryKey),
    MinBitRate,
    MinBitDepth,
    MinLength,
    MinFolderFiles,
}

impl QueryKeys for ResultKey {
    const NAMES: &'static [(&'static str, Self)] = &[
        ("user", Self::Common(QueryKey::User)),
        ("folder", Self::Common(QueryKey::Folder)),
        ("file", Self::Common(QueryKey::File)),
        ("ext", Self::Common(QueryKey::Extension)),
        ("minsize", Self::Common(QueryKey::MinSize)),
        ("minfilesize", Self::Common(QueryKey::MinSize)),
        ("minfs", Self::Common(QueryKey::MinSize)),
        ("maxsize", Self::Common(QueryKey::MaxSize)),
        ("minbitrate", Self::MinBitRate),
        ("minbr", Self::MinBitRate),
        ("minbitdepth", Self::MinBitDepth),
        ("minbd", Self::MinBitDepth),
        ("minlength", Self::MinLength),
        ("minlen", Self::MinLength),
        ("minfilesinfolder", Self::MinFolderFiles),
        ("minfif", Self::MinFolderFiles),
    ];

    fn accepts(self, value: &str) -> bool {
        self.test(value).is_some()
    }
}

impl ResultKey {
    fn test(self, value: &str) -> Option<Test> {
        match self {
            Self::Common(key) => key.test(value).map(Test::Common),
            Self::MinBitRate => value.parse().ok().map(Test::MinBitRate),
            Self::MinBitDepth => value.parse().ok().map(Test::MinBitDepth),
            Self::MinLength => parse_length(value).map(Test::MinLength),
            Self::MinFolderFiles => value.parse().ok().map(Test::MinFolderFiles),
        }
    }
}

/// Seconds, or `m:ss`.
fn parse_length(value: &str) -> Option<u32> {
    match value.split_once(':') {
        Some((minutes, seconds)) => {
            let seconds = seconds
                .parse::<u32>()
                .ok()
                .filter(|seconds| *seconds < 60)?;
            minutes
                .parse::<u32>()
                .ok()?
                .checked_mul(60)?
                .checked_add(seconds)
        }
        None => value.parse().ok(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Test {
    Common(QueryTest),
    /// The path contains this. Not the user name, which every file of a user shares: only
    /// `user:` looks there.
    Path(String),
    Lossless,
    Lossy,
    ConstantBitRate,
    VariableBitRate,
    // A file that does not say passes these.
    MinBitRate(u32),
    MinBitDepth(u32),
    MinLength(u32),
    /// The user has at least this many files in the results.
    MinFolderFiles(usize),
}

impl Test {
    /// The bare words with a meaning.
    fn flag(word: &str) -> Option<Self> {
        Some(match word {
            "islossless" => Self::Lossless,
            "islossy" => Self::Lossy,
            "iscbr" => Self::ConstantBitRate,
            "isvbr" => Self::VariableBitRate,
            _ => return None,
        })
    }

    fn passes(&self, file: &users::File, item: &Searchable) -> bool {
        let known = |value: Option<u32>| value.is_some_and(|value| value != 0);
        match self {
            // Results have no times.
            Self::Common(test) => item.passes(test, jiff::Timestamp::UNIX_EPOCH),
            Self::Path(text) => item.path().contains(text),
            Self::Lossless => known(file.sample_rate) && known(file.bit_depth),
            Self::Lossy => !known(file.sample_rate) && !known(file.bit_depth),
            Self::ConstantBitRate => file.is_variable_bit_rate == Some(false),
            Self::VariableBitRate => file.is_variable_bit_rate == Some(true),
            Self::MinBitRate(least) => file.bit_rate.is_none_or(|rate| rate >= *least),
            Self::MinBitDepth(least) => file.bit_depth.is_none_or(|depth| depth >= *least),
            Self::MinLength(least) => file
                .duration_seconds()
                .is_none_or(|length| length >= *least),
            // Tested once per user (`Filter::matches_count`).
            Self::MinFolderFiles(_) => true,
        }
    }
}

/// A parsed filter: a file must meet every term.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Filter {
    /// Terms about one file, and whether it must not pass.
    files: Vec<(bool, Test)>,
    /// Terms about how many files a user has: the least, and whether it is too many.
    counts: Vec<(bool, usize)>,
}

impl Filter {
    /// Like the search of the transfer lists: a term without a value is left out, and one
    /// whose value its key cannot have is looked for as text.
    pub(super) fn parse(text: &str) -> Self {
        let mut filter = Self::default();
        for token in tokens::<ResultKey>(text) {
            let value = token.value.trim().to_lowercase();
            if value.is_empty() {
                continue;
            }
            let test = match token.key {
                Some(key) => key
                    .test(&value)
                    .unwrap_or_else(|| Test::Path(format!("{}:{value}", key.name()))),
                None => Test::flag(&value)
                    .filter(|_| !token.quoted)
                    .unwrap_or(Test::Path(value)),
            };
            match test {
                Test::MinFolderFiles(least) => filter.counts.push((token.negated, least)),
                test => filter.files.push((token.negated, test)),
            }
        }
        filter
    }

    pub(super) fn matches_count(&self, count: usize) -> bool {
        self.counts
            .iter()
            .all(|(negated, least)| (count >= *least) != *negated)
    }

    pub(super) fn matches(&self, username: &str, file: &users::File) -> bool {
        if self.files.is_empty() {
            return true;
        }
        let item = Searchable::file(username, &file.filename, file.size);
        self.files
            .iter()
            .all(|(negated, test)| test.passes(file, &item) != *negated)
    }
}

const NUMBER_HINT: &str = "Use a whole number";
pub(super) const FIELDS: &[QueryField<ResultKey>] = &[
    field(ResultKey::Common(QueryKey::User), "User", "Name", ""),
    field(
        ResultKey::Common(QueryKey::Folder),
        "Folder",
        "Part of the path",
        "",
    ),
    field(
        ResultKey::Common(QueryKey::File),
        "File name",
        "Part of the name",
        "",
    ),
    field(
        ResultKey::Common(QueryKey::Extension),
        "File type",
        "flac, mp3",
        "",
    ),
    field(
        ResultKey::Common(QueryKey::MinSize),
        "Min size",
        "10 MB",
        SIZE_HINT,
    ),
    field(
        ResultKey::Common(QueryKey::MaxSize),
        "Max size",
        "1 GB",
        SIZE_HINT,
    ),
    field(
        ResultKey::MinBitRate,
        "Min bit rate",
        "320 (kbps)",
        NUMBER_HINT,
    ),
    field(ResultKey::MinBitDepth, "Min bit depth", "24", NUMBER_HINT),
    field(
        ResultKey::MinLength,
        "Min length",
        "3:20",
        "Use seconds or m:ss",
    ),
    field(
        ResultKey::MinFolderFiles,
        "Min files per user",
        "8",
        NUMBER_HINT,
    ),
];

const QUALITIES: &[&str] = &["islossless", "islossy"];
const BIT_RATES: &[&str] = &["iscbr", "isvbr"];

/// The selects in use, for the count on the button.
pub(super) fn flags_used(text: &str) -> usize {
    [QUALITIES, BIT_RATES]
        .into_iter()
        .filter(|flags| !query_flag::<ResultKey>(text, flags).is_empty())
        .count()
}

#[component]
pub(super) fn FilterFields(text: RwSignal<String>) -> impl IntoView {
    let select = move |id: &'static str,
                       label: &'static str,
                       flags: &'static [&'static str],
                       options: Vec<(&'static str, &'static str)>| {
        let value = Signal::derive(move || {
            text.with(|text| query_flag::<ResultKey>(text, flags).to_owned())
        });
        view! {
            <Field id label>
                <Select value options on_change=move |chosen: String| {
                    text.update(|text| *text = with_query_flag::<ResultKey>(text, flags, &chosen));
                }/>
            </Field>
        }
    };
    view! {
        <QueryFields query=text fields=FIELDS id="results">
            {select("results-quality", "Quality", QUALITIES,
                vec![("", "Any"), ("islossless", "Lossless"), ("islossy", "Lossy")])}
            {select("results-bit-rate", "Bit rate type", BIT_RATES,
                vec![("", "Any"), ("iscbr", "Constant"), ("isvbr", "Variable")])}
        </QueryFields>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_files_by_every_term() {
        let flac = users::File {
            filename: "Music\\The Album\\01 Song.flac".into(),
            size: 30 << 20,
            bit_depth: Some(16),
            sample_rate: Some(44_100),
            duration_ms: Some(200_000),
            ..Default::default()
        };
        let mp3 = users::File {
            filename: "Music\\Live\\Song.mp3".into(),
            size: 5 << 20,
            bit_rate: Some(192),
            is_variable_bit_rate: Some(true),
            ..Default::default()
        };
        for (text, expected) in [
            ("", (true, true)),
            ("song ALBUM", (true, false)),
            ("\"the album\"", (true, false)),
            ("\"album the\"", (false, false)),
            ("song -live", (true, false)),
            ("song NOT live", (true, false)),
            // Plain words look at the path only.
            ("bob", (false, false)),
            ("-bob", (true, true)),
            ("user:bob", (true, true)),
            ("-user:bob", (false, false)),
            ("folder:live", (false, true)),
            ("file:live", (false, false)),
            ("ext:flac", (true, false)),
            ("-ext:flac", (false, true)),
            ("minsize:10mb", (true, false)),
            ("minfilesize:10485760", (true, false)),
            ("maxsize:10mb", (false, true)),
            // A file that does not say passes a minimum.
            ("minbitrate:320", (true, false)),
            ("-minbr:320", (false, true)),
            ("minbitdepth:24", (false, true)),
            ("minlen:201", (false, true)),
            ("minlength:3:20", (true, true)),
            ("islossless", (true, false)),
            ("-islossless", (false, true)),
            ("islossy isvbr", (false, true)),
            ("iscbr", (false, false)),
            ("\"islossless\"", (false, false)),
            ("minbitrate:", (true, true)),
            ("minbitrate:high", (false, false)),
        ] {
            let filter = Filter::parse(text);
            let passed = (filter.matches("Bob", &flac), filter.matches("Bob", &mp3));
            assert_eq!(passed, expected, "{text}");
        }
        let count = |text, files| Filter::parse(text).matches_count(files);
        assert!(count("minfif:8", 8) && !count("minfif:8", 7));
        assert!(count("-minfif:8", 7) && !count("-minfif:8", 8));
    }
}
