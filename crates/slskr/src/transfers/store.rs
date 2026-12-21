use std::{borrow::Cow, rc::Rc, sync::LazyLock, time::Duration};

use jiff::Timestamp;
use regex::Regex;
use rusqlite::{
    Connection, OptionalExtension, Row, params,
    types::{Value, ValueRef},
    vtab::array::Array,
};
use slskr_types::{
    config::RetentionConfig,
    transfers::{
        Batch, CompletedFilter, Transfer, TransferDirection, TransferState, TransferStateCount,
    },
};
use uuid::Uuid;

use super::backoff;
use crate::db::Database;

/// Rows removed from the list are deleted this long after they ended. Their totals stay
/// in the report rollups.
pub(super) const PURGE_AFTER: Duration = Duration::from_hours(30 * 24);
/// Most rows one [`purge`] deletes (about 40 ms warm on the live database).
const PURGE_BATCH: i64 = 2000;

pub(crate) const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE transfer_batches (
    id TEXT PRIMARY KEY, search_id TEXT, username TEXT NOT NULL,
    created_at TEXT NOT NULL, destination TEXT, external_id TEXT
);
CREATE TABLE transfers (
    id TEXT PRIMARY KEY, batch_id TEXT, username TEXT NOT NULL, direction TEXT NOT NULL,
    filename TEXT NOT NULL, size INTEGER NOT NULL, start_offset INTEGER NOT NULL DEFAULT 0,
    state INTEGER NOT NULL, state_description TEXT, requested_at TEXT NOT NULL, enqueued_at TEXT,
    started_at TEXT, ended_at TEXT, bytes_transferred INTEGER NOT NULL DEFAULT 0,
    average_speed REAL NOT NULL DEFAULT 0, exception TEXT, attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT, removed INTEGER NOT NULL DEFAULT 0, place_in_queue INTEGER
);
CREATE INDEX ix_transfers_username ON transfers(username);
CREATE INDEX ix_transfers_state ON transfers(state);
CREATE INDEX ix_transfers_batch_id ON transfers(batch_id);
CREATE INDEX ix_transfers_file ON transfers(direction, username, filename);
"#,
    // Folder downloads: the remote folder the file is saved relative to.
    "ALTER TABLE transfers ADD COLUMN root TEXT;",
    "CREATE INDEX ix_transfers_recent ON transfers(direction, ended_at DESC) WHERE (state & 16) != 0;
     CREATE INDEX ix_transfers_active ON transfers(direction) WHERE (state & 16) = 0;",
    "CREATE INDEX ix_transfers_report_state_end ON transfers(state, ended_at) WHERE ended_at IS NOT NULL;
     CREATE INDEX ix_transfers_report_errors_end ON transfers(direction, ended_at)
         WHERE (state & ~48) != 0 AND ended_at IS NOT NULL;",
    include_str!("migrations/chart.sql"),
    // Lets `MIN(requested_at)` (the reports' earliest date) read one index entry.
    "CREATE INDEX ix_transfers_requested_at ON transfers(requested_at);",
    // No query filters on `state` alone (they use the partial and report indexes), but
    // every state change had to update it.
    "DROP INDEX ix_transfers_state;",
    include_str!("migrations/integer_times.sql"),
    // The only lookup by file (superseding a listed, completed transfer when the file is
    // requested again) wants listed rows only. The full index also held every removed
    // row, so a peer that re-requested one file thousands of times made each request scan
    // thousands of entries; it was also a fifth of a large database.
    "DROP INDEX ix_transfers_file;
     CREATE INDEX ix_transfers_listed_file ON transfers(direction, username, filename)
         WHERE removed = 0 AND (state & 16) != 0;",
    include_str!("migrations/report_hours.sql"),
    include_str!("migrations/compact.sql"),
    include_str!("migrations/error_messages.sql"),
    include_str!("migrations/offline_errors.sql"),
    include_str!("migrations/list_counts.sql"),
    include_str!("migrations/list_matches.sql"),
    // The upload backoff across a restart (`backoff::Saved`): a file's strikes, or with
    // `filename` '' a user's streak. Times are nanoseconds.
    "CREATE TABLE upload_backoff (
        username TEXT NOT NULL, filename TEXT NOT NULL, failures INTEGER NOT NULL,
        refusals INTEGER NOT NULL, aborts INTEGER NOT NULL, aborting_since INTEGER,
        reached INTEGER NOT NULL, last INTEGER NOT NULL,
        PRIMARY KEY (username, filename)
    ) WITHOUT ROWID;",
];

/// `error` with the IPv4 peer addresses in it (`a.b.c.d` or `a.b.c.d:port`) replaced by
/// `<address>`, so the same failure from different peers is stored once and counted
/// together in the reports.
pub(crate) fn mask_addresses(error: &str) -> Cow<'_, str> {
    static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b\d{1,3}(?:\.\d{1,3}){3}(?::\d{1,5})?\b").expect("valid address pattern")
    });
    ADDRESS.replace_all(error, "<address>")
}

/// A transfer id as stored: the 16 bytes of a canonical (lowercase, hyphenated) UUID,
/// else the text as given.
pub(crate) fn key(id: &str) -> Value {
    match Uuid::try_parse(id) {
        Ok(uuid) if uuid.hyphenated().to_string() == id => Value::Blob(uuid.as_bytes().to_vec()),
        _ => Value::Text(id.to_owned()),
    }
}

/// A stored transfer id (see [`key`]).
pub(crate) fn id(row: &Row<'_>, i: usize) -> rusqlite::Result<String> {
    match row.get_ref(i)? {
        ValueRef::Blob(bytes) => Uuid::from_slice(bytes)
            .map(|uuid| uuid.hyphenated().to_string())
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    i,
                    rusqlite::types::Type::Blob,
                    Box::new(error),
                )
            }),
        _ => row.get(i),
    }
}

/// The id of a stored text, inserting it first if it is new.
fn intern(
    db: &Connection,
    select: &str,
    insert: &str,
    values: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<i64> {
    if let Some(id) = db
        .prepare_cached(select)?
        .query_row(values, |row| row.get(0))
        .optional()?
    {
        return Ok(id);
    }
    db.prepare_cached(insert)?.execute(values)?;
    Ok(db.last_insert_rowid())
}

/// The `transfer_files` id of `filename`.
fn file_id(db: &Connection, filename: &str) -> rusqlite::Result<i64> {
    // Split after the last separator, as the migration does.
    let (path, name) = filename.split_at(filename.rfind(['/', '\\']).map_or(0, |i| i + 1));
    let directory = intern(
        db,
        "SELECT directory_id FROM transfer_directories WHERE path = ?1",
        "INSERT INTO transfer_directories (path) VALUES (?1)",
        &[&path],
    )?;
    intern(
        db,
        "SELECT file_id FROM transfer_files WHERE directory_id = ?1 AND name = ?2",
        "INSERT INTO transfer_files (directory_id, name) VALUES (?1, ?2)",
        &[&directory, &name],
    )
}

/// The `transfer_errors` id of an error, masked.
fn error_id(db: &Connection, error: Option<&str>) -> rusqlite::Result<Option<i64>> {
    error
        .map(|error| {
            intern(
                db,
                "SELECT error_id FROM transfer_errors WHERE exception = ?1",
                "INSERT INTO transfer_errors (exception) VALUES (?1)",
                &[&mask_addresses(error)],
            )
        })
        .transpose()
}

// `transfers.state` keeps the Soulseek transfer state bits (Requested 1, Queued 2,
// Initializing 4, InProgress 8, Completed 16, Succeeded 32, Cancelled 64, TimedOut 128,
// Errored 256, Rejected 512, Aborted 1024, Locally 2048, Remotely 4096); the queries test
// `state & 16` for completion.

/// The API state of stored (or wire) state bits.
pub(crate) fn state_from_bits(bits: u32) -> TransferState {
    if bits & 16 != 0 {
        [
            (32, TransferState::Succeeded),
            (64, TransferState::Cancelled),
            (128, TransferState::TimedOut),
            (512, TransferState::Rejected),
            (1024, TransferState::Aborted),
        ]
        .into_iter()
        .find(|(bit, _)| bits & bit != 0)
        .map_or(TransferState::Errored, |(_, state)| state)
    } else if bits & 8 != 0 {
        TransferState::InProgress
    } else if bits & 4 != 0 {
        TransferState::Initializing
    } else if bits & 2 != 0 {
        if bits & 4096 != 0 {
            TransferState::QueuedRemotely
        } else {
            TransferState::QueuedLocally
        }
    } else {
        TransferState::Requested
    }
}

/// The stored bits of a state.
pub(crate) fn state_to_bits(state: TransferState) -> u32 {
    match state {
        TransferState::Requested => 1,
        TransferState::QueuedLocally => 2 | 2048,
        TransferState::QueuedRemotely => 2 | 4096,
        TransferState::Initializing => 4,
        TransferState::InProgress => 8,
        TransferState::Succeeded => 16 | 32,
        TransferState::Cancelled => 16 | 64,
        TransferState::TimedOut => 16 | 128,
        TransferState::Errored => 16 | 256,
        TransferState::Rejected => 16 | 512,
        TransferState::Aborted => 16 | 1024,
    }
}

/// `SELECT <the columns [`transfer`] reads, and seq> FROM transfer_details <rest>`, as a
/// constant for `prepare_cached`. `seq` is the row's `rowid`.
macro_rules! select {
    ($($rest:literal),+) => {
        concat!(
            "SELECT id, batch_id, username, direction, filename, size, state, requested_at, \
             enqueued_at, started_at, ended_at, bytes_transferred, average_speed, place_in_queue, \
             exception, attempts, next_attempt_at, removed, root, seq \
             FROM transfer_details ",
            $($rest),+
        )
    };
}

/// The text filter tested on one row of `transfer_details`, as the filter is defined.
macro_rules! text_test {
    () => {
        "(instr(lower(username), :query) > 0 OR instr(lower(filename), :query) > 0)"
    };
}

/// Which transfers a list returns: every active one, and the completed ones `completed`
/// selects (all of them in list order, or a page of the newest with `recent_completed`).
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct ListFilter {
    pub(crate) username: Option<String>,
    pub(crate) include_removed: bool,
    pub(crate) recent_completed: Option<u32>,
    pub(crate) completed_offset: u32,
    pub(crate) completed: CompletedFilter,
    /// Lower-case text the user name or the file name contains.
    pub(crate) query: Option<String>,
    /// Only rows after the one with this `seq`: where a [part of the list](list_part) starts.
    #[serde(skip)]
    pub(crate) after: Option<i64>,
}

/// The rows the text filter matches: those of the files whose path, or of the users whose
/// name, contains the text (`instr(lower(..))`, as the filter always matched). Found
/// through the interned paths and the per-user counts, not by testing every listed row
/// (`migrations/list_matches.sql`).
struct Matches {
    files: Array,
    users: Array,
    /// Rows of the matched files, and of the matched users, in the list; a row can be both.
    file_rows: u64,
    user_rows: u64,
}

/// How the list reaches the matched rows.
#[derive(Clone, Copy, PartialEq)]
enum Plan {
    /// Test the text on each row of the list, without finding the [`Matches`] first: for
    /// one user's rows, which are few, and to try the newest completed rows (`window`)
    /// before anything else, which fills a page at once when most rows match.
    Test { window: Option<u32> },
    /// Look the matches up by file and user, then sort them: few rows match.
    Lookup,
    /// Walk the list in its order and test each row against the matches: many match, so
    /// a page fills fast.
    Scan,
}

impl Matches {
    fn find(
        db: &Connection,
        direction: TransferDirection,
        include_removed: bool,
        query: &str,
    ) -> rusqlite::Result<Self> {
        // `LIKE` ignores ASCII case, as `lower` does, so it matches the lower-case text
        // like `instr(lower(..))` once its wildcards are escaped, and twice as fast.
        let pattern = format!(
            "%{}%",
            query
                .replace('!', "!!")
                .replace('%', "!%")
                .replace('_', "!_")
        );
        let params = params![direction_name(direction), include_removed, pattern];
        // A folder path ends with its separator, so text without one matches a path when
        // it matches the folder or the file name: no need to join each path together.
        let matched_files = if query.contains(['/', '\\']) {
            "SELECT f.file_id FROM transfer_files f JOIN transfer_directories d USING (directory_id)
             WHERE d.path || f.name LIKE ?3 ESCAPE '!'"
        } else {
            "SELECT file_id FROM transfer_files WHERE name LIKE ?3 ESCAPE '!'
             UNION ALL SELECT file_id FROM transfer_files WHERE directory_id IN (
                 SELECT directory_id FROM transfer_directories WHERE path LIKE ?3 ESCAPE '!')"
        };
        let (mut files, mut file_rows) = (Vec::new(), 0);
        let mut found = db.prepare_cached(&format!(
            "SELECT file_id, SUM(files) FROM transfer_file_counts
             WHERE direction = ?1 AND (?2 OR removed = 0) AND file_id IN ({matched_files})
             GROUP BY file_id"
        ))?;
        let mut rows = found.query(params)?;
        while let Some(row) = rows.next()? {
            files.push(Value::Integer(row.get(0)?));
            file_rows += row.get::<_, u64>(1)?;
        }
        let (mut users, mut user_rows) = (Vec::new(), 0);
        let mut found = db.prepare_cached(
            "SELECT username, SUM(files) FROM transfer_user_counts
             WHERE direction = ?1 AND (?2 OR removed = 0) AND username LIKE ?3 ESCAPE '!'
             GROUP BY username",
        )?;
        let mut rows = found.query(params)?;
        while let Some(row) = rows.next()? {
            users.push(Value::Text(row.get(0)?));
            user_rows += row.get::<_, u64>(1)?;
        }
        Ok(Self {
            files: Rc::new(files),
            users: Rc::new(users),
            file_rows,
            user_rows,
        })
    }

    /// Looking up `rows` costs about this many rows scanned in list order.
    const LOOKUP_COST: u64 = 4;

    /// Whether to look the matches up or scan for them, to fill the first `wanted` rows of
    /// a list of `listed` rows (`None`: all of them).
    fn plan(&self, listed: u64, wanted: Option<u64>) -> Plan {
        let matched = self.file_rows + self.user_rows;
        // Matches are spread evenly through the list, as far as anything is known.
        let scanned = wanted.map_or(listed, |wanted| {
            (wanted.saturating_mul(listed) / matched.max(1)).min(listed)
        });
        if matched.saturating_mul(Self::LOOKUP_COST) < scanned {
            Plan::Lookup
        } else {
            Plan::Scan
        }
    }

    fn bind<'a>(&'a self, params: &mut Vec<(&'static str, &'a dyn rusqlite::ToSql)>) {
        params.push((":files", &self.files));
        params.push((":users", &self.users));
    }
}

/// The newest completed rows the list tests the text on before finding the [`Matches`]
/// (about 2 ms). When most rows match, the page is among them. Tests use a window
/// smaller than their lists.
const PROBE_WINDOW: u32 = if cfg!(test) { 30 } else { 2000 };

/// Listed rows in a direction (removed ones too with `include_removed`), from the counts.
fn listed(
    db: &Connection,
    direction: TransferDirection,
    include_removed: bool,
) -> rusqlite::Result<u64> {
    db.prepare_cached(
        "SELECT coalesce(SUM(files), 0) FROM transfer_list_counts
         WHERE direction = ?1 AND (?2 OR removed = 0)",
    )?
    .query_row(params![direction_name(direction), include_removed], |row| {
        row.get(0)
    })
}

impl ListFilter {
    /// The `WHERE` clause every part of the list shares, with its parameters. With a text
    /// filter, `plan` says how the clause reaches the [`Matches`] (bound with
    /// [`Matches::bind`]).
    fn base(
        &self,
        direction: TransferDirection,
        plan: Plan,
    ) -> (String, Vec<(&'static str, Value)>) {
        let mut sql = String::from("WHERE direction = :direction AND (:removed OR NOT removed)");
        let mut params = vec![
            (":direction", Value::Text(direction_name(direction).into())),
            (":removed", Value::Integer(self.include_removed.into())),
        ];
        if let Some(username) = &self.username {
            sql.push_str(" AND username = :username");
            params.push((":username", Value::Text(username.clone())));
        }
        if let Some(after) = self.after {
            sql.push_str(" AND seq > :after");
            params.push((":after", Value::Integer(after)));
        }
        if let Some(query) = &self.query {
            sql.push_str(match plan {
                Plan::Test { .. } => {
                    params.push((":query", Value::Text(query.clone())));
                    concat!(" AND ", text_test!())
                }
                Plan::Lookup => {
                    " AND seq IN (SELECT rowid FROM transfers WHERE file_id IN rarray(:files)
                     UNION SELECT rowid FROM transfers WHERE username IN rarray(:users))"
                }
                // `+` keeps SQLite from looking up every match by index: here there are
                // too many, and the list's own order finds a page sooner.
                Plan::Scan => " AND (+file_id IN rarray(:files) OR +username IN rarray(:users))",
            });
        }
        (sql, params)
    }

    /// The list query. The completed part keeps `(state & 16) != 0` so that SQLite can
    /// page through the partial `ix_transfers_recent` index.
    fn sql(
        &self,
        direction: TransferDirection,
        plan: Plan,
    ) -> (String, Vec<(&'static str, Value)>) {
        let (base, mut params) = self.base(direction, plan);
        let columns = select!("");
        let completed = match self.completed {
            CompletedFilter::All => Some("(state & 16) != 0"),
            CompletedFilter::Succeeded => Some("(state & 16) != 0 AND (state & 32) != 0"),
            CompletedFilter::Failed => Some("(state & 16) != 0 AND (state & 32) = 0"),
            CompletedFilter::None => None,
        };
        let sql = match (self.recent_completed, completed) {
            (_, None) => format!("{columns}{base} AND (state & 16) = 0 ORDER BY seq"),
            (None, Some(completed)) => {
                format!("{columns}{base} AND ((state & 16) = 0 OR ({completed})) ORDER BY seq")
            }
            (Some(limit), Some(completed)) => {
                params.push((":limit", Value::Integer(limit.into())));
                params.push((":offset", Value::Integer(self.completed_offset.into())));
                match plan {
                    // The newest rows of the list, in its order, tested until the page is
                    // full: a nested query, so SQLite stops reading rows there.
                    Plan::Test {
                        window: Some(window),
                    } => {
                        params.push((":window", Value::Integer(window.into())));
                        let (plain, _) = ListFilter {
                            query: None,
                            ..self.clone()
                        }
                        .base(direction, plan);
                        format!(
                            "{columns}{base} AND (state & 16) = 0 UNION ALL SELECT * FROM \
                             (SELECT * FROM ({columns}{plain} AND {completed} \
                             ORDER BY ended_at DESC, seq DESC LIMIT :window) \
                             WHERE {} LIMIT :limit OFFSET :offset)",
                            text_test!()
                        )
                    }
                    _ => format!(
                        "{columns}{base} AND (state & 16) = 0 UNION ALL SELECT * FROM \
                         ({columns}{base} AND {completed} \
                         ORDER BY ended_at DESC, seq DESC LIMIT :limit OFFSET :offset)"
                    ),
                }
            }
        };
        (sql, params)
    }
}

/// Binds named parameters given as owned values.
fn named<'a>(params: &'a [(&'static str, Value)]) -> Vec<(&'static str, &'a dyn rusqlite::ToSql)> {
    params
        .iter()
        .map(|(name, value)| (*name, value as &dyn rusqlite::ToSql))
        .collect()
}

pub(crate) fn direction_name(direction: TransferDirection) -> &'static str {
    match direction {
        TransferDirection::Download => "Download",
        TransferDirection::Upload => "Upload",
    }
}

/// The direction a `transfers.direction` value names.
pub(crate) fn parse_direction(name: &str) -> TransferDirection {
    if name == "Upload" {
        TransferDirection::Upload
    } else {
        TransferDirection::Download
    }
}

/// A transfer time as stored: nanoseconds since the Unix epoch, saturated outside the
/// range `i64` covers (years 1677 to 2262).
pub(crate) fn timestamp(time: Timestamp) -> i64 {
    let nanos = time.as_nanosecond();
    i64::try_from(nanos).unwrap_or(if nanos < 0 { i64::MIN } else { i64::MAX })
}

/// A stored transfer time.
pub(crate) fn date(row: &Row<'_>, i: usize) -> rusqlite::Result<Option<Timestamp>> {
    Ok(row.get::<_, Option<i64>>(i)?.map(|nanos| {
        Timestamp::from_nanosecond(i128::from(nanos)).unwrap_or(Timestamp::UNIX_EPOCH)
    }))
}

/// Batch times stay RFC 3339 text; nothing compares them.
fn rfc3339(time: Timestamp) -> String {
    format!("{time:.9}")
}

fn text_date(row: &Row<'_>, i: usize) -> rusqlite::Result<Option<Timestamp>> {
    row.get::<_, Option<String>>(i)?
        .map(|text| {
            text.parse().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    i,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()
}

fn transfer(row: &Row<'_>) -> rusqlite::Result<Transfer> {
    let mut transfer = Transfer {
        id: id(row, 0)?,
        batch_id: row.get(1)?,
        username: row.get(2)?,
        direction: parse_direction(row.get_ref(3)?.as_str()?),
        filename: row.get(4)?,
        size: row.get(5)?,
        state: state_from_bits(row.get(6)?),
        requested_at: date(row, 7)?.ok_or(rusqlite::Error::InvalidQuery)?,
        enqueued_at: date(row, 8)?,
        started_at: date(row, 9)?,
        ended_at: date(row, 10)?,
        bytes_transferred: row.get(11)?,
        average_speed: row.get(12)?,
        place_in_queue: row.get(13)?,
        error: row.get(14)?,
        attempts: row.get(15)?,
        next_attempt_at: date(row, 16)?,
        removed: row.get(17)?,
        root: row.get(18)?,
        bytes_remaining: 0,
        elapsed_ms: None,
        percent_complete: 0.0,
        remaining_ms: None,
    };
    transfer.refresh_derived(Timestamp::now());
    Ok(transfer)
}

/// An upload started in the last week, for the upload limits.
pub(super) struct Started {
    pub username: String,
    pub started_at: Timestamp,
    pub size: u64,
    pub succeeded: bool,
}

/// Unfinished transfers found in the store at startup, already moved back to the queue.
pub(super) struct Recovered {
    /// Uploads started in the last week, for the upload limits.
    pub history: Vec<Started>,
    pub downloads: Vec<Transfer>,
    /// Uploads that were queued or running, in the order they were queued.
    pub uploads: Vec<Transfer>,
}

pub(super) async fn initialize(db: &Database) -> anyhow::Result<Recovered> {
    db.call(|db| {
        let tx = db.transaction()?;
        let now = Timestamp::now();
        tx.execute(
            "UPDATE transfers SET state = 1040, ended_at = ?1,
                next_attempt_at = NULL, error_id = ?2
                WHERE (state & 16) = 0 AND removed",
            params![
                timestamp(now),
                error_id(&tx, Some("Interrupted by daemon shutdown"))?
            ],
        )?;
        // The peer still wants an upload that a restart interrupted: queue it again in
        // its old place. Sending resumes from whatever offset the peer then asks for.
        tx.execute(
            "UPDATE transfers SET state = 2050, ended_at = NULL,
                started_at = NULL, next_attempt_at = NULL, place_in_queue = NULL, error_id = NULL
                WHERE direction = 'Upload' AND (state & 16) = 0",
            [],
        )?;
        // An interrupted negotiation is not a failed attempt. Move it back to the
        // queue once, while preserving delays for already scheduled retries.
        tx.execute(
            "UPDATE transfers SET state = 2050, ended_at = NULL,
                attempts = CASE WHEN next_attempt_at IS NULL THEN MAX(0, attempts - 1) ELSE attempts END,
                next_attempt_at = COALESCE(next_attempt_at, ?1), place_in_queue = NULL
                WHERE direction = 'Download' AND (state & 16) = 0",
            [timestamp(now)],
        )?;
        // Only finished rows have a start left (the requeue above cleared the rest), and
        // they ended after they started: bounding `ended_at` lets this read the last week
        // from `ix_transfers_recent` instead of scanning the whole table at startup.
        let history = {
            let mut stmt = tx.prepare("SELECT username, started_at, size, state FROM transfers
                WHERE direction = 'Upload' AND (state & 16) != 0
                    AND ended_at >= ?1 AND started_at >= ?1")?;
            stmt.query_map([timestamp(now - jiff::SignedDuration::from_hours(24 * 7))], |row| Ok(Started {
                username: row.get(0)?,
                started_at: date(row, 1)?.ok_or(rusqlite::Error::InvalidQuery)?,
                size: row.get(2)?,
                succeeded: state_from_bits(row.get(3)?) == TransferState::Succeeded,
            }))?.collect::<rusqlite::Result<_>>()?
        };
        let unfinished = |direction: &str| -> rusqlite::Result<Vec<Transfer>> {
            let mut stmt = tx.prepare(select!("WHERE direction = ?1 AND (state & 16) = 0 ORDER BY seq"))?;
            stmt.query_map([direction], transfer)?.collect()
        };
        let downloads = unfinished("Download")?;
        let uploads = unfinished("Upload")?;
        tx.commit()?;
        Ok(Recovered { history, downloads, uploads })
    }).await
}

/// Stores new transfers. Returns the ids of completed transfers of the same files that
/// they superseded (now removed from the list).
/// Replaces the saved upload backoff with `records` (at shutdown).
pub(super) async fn save_backoff(
    db: &Database,
    records: Vec<backoff::Saved>,
) -> anyhow::Result<()> {
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute("DELETE FROM upload_backoff", [])?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO upload_backoff VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for r in records {
                insert.execute(params![
                    r.username,
                    r.filename.unwrap_or_default(),
                    r.failures,
                    r.refusals,
                    r.aborts,
                    r.aborting_since.map(timestamp),
                    r.reached,
                    timestamp(r.last),
                ])?;
            }
        }
        tx.commit()
    })
    .await
}

/// The upload backoff saved by [`save_backoff`], which is then cleared.
pub(super) async fn load_backoff(db: &Database) -> anyhow::Result<Vec<backoff::Saved>> {
    db.call(|db| {
        let tx = db.transaction()?;
        let records = tx
            .prepare("SELECT * FROM upload_backoff")?
            .query_map([], |row| {
                let filename: String = row.get(1)?;
                Ok(backoff::Saved {
                    username: row.get(0)?,
                    filename: (!filename.is_empty()).then_some(filename),
                    failures: row.get(2)?,
                    refusals: row.get(3)?,
                    aborts: row.get(4)?,
                    aborting_since: date(row, 5)?,
                    reached: row.get(6)?,
                    last: date(row, 7)?.ok_or(rusqlite::Error::InvalidQuery)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        tx.execute("DELETE FROM upload_backoff", [])?;
        tx.commit()?;
        Ok(records)
    })
    .await
}

pub(super) async fn insert(db: &Database, transfers: Vec<Transfer>) -> anyhow::Result<Vec<String>> {
    db.call(move |db| {
        let tx = db.transaction()?;
        let mut superseded = Vec::new();
        {
            let mut supersede = tx.prepare_cached("UPDATE transfers SET removed = 1 WHERE direction = ?1 AND username = ?2
                AND file_id = ?3 AND removed = 0 AND (state & 16) != 0 RETURNING id")?;
            let mut insert = tx.prepare_cached("INSERT INTO transfers (id, batch_id, username, direction, file_id, size,
                state, requested_at, enqueued_at, removed, root) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)")?;
            for t in transfers {
                let direction = direction_name(t.direction);
                let file = file_id(&tx, &t.filename)?;
                for id in supersede.query_map(params![direction, t.username, file], |row| id(row, 0))? {
                    superseded.push(id?);
                }
                insert.execute(params![key(&t.id), t.batch_id, t.username, direction, file, t.size,
                    state_to_bits(t.state), timestamp(t.requested_at), t.enqueued_at.map(timestamp), t.removed, t.root])?;
            }
        }
        tx.commit()?;
        Ok(superseded)
    }).await
}

/// Stores the progress and outcome of unfinished transfers.
pub(super) async fn save(db: &Database, transfers: Vec<Transfer>) -> anyhow::Result<()> {
    db.call(move |db| {
        let tx = db.transaction()?;
        {
            let mut stmt = tx.prepare_cached("UPDATE transfers SET size = ?2, state = ?3, enqueued_at = ?4,
                started_at = ?5, ended_at = ?6, bytes_transferred = ?7, average_speed = ?8, error_id = ?9,
                attempts = ?10, next_attempt_at = ?11, removed = MAX(removed, ?12), place_in_queue = ?13
                WHERE id = ?1 AND (state & 16) = 0 AND attempts <= ?10")?;
            for t in transfers {
                let error = error_id(&tx, t.error.as_deref())?;
                stmt.execute(params![key(&t.id), t.size, state_to_bits(t.state), t.enqueued_at.map(timestamp),
                    t.started_at.map(timestamp), t.ended_at.map(timestamp), t.bytes_transferred, t.average_speed.max(0.0),
                    error, t.attempts, t.next_attempt_at.map(timestamp), t.removed, t.place_in_queue])?;
            }
        }
        tx.commit()
    }).await
}

pub(super) async fn list(
    db: &Database,
    direction: TransferDirection,
    filter: ListFilter,
) -> anyhow::Result<Vec<Transfer>> {
    db.call(move |db| {
        let run = |plan: Plan, matches: Option<&Matches>| {
            let (sql, params) = filter.sql(direction, plan);
            let mut params = named(&params);
            if let Some(matches) = matches {
                matches.bind(&mut params);
            }
            db.prepare_cached(&sql)?
                .query_map(params.as_slice(), transfer)?
                .collect::<rusqlite::Result<Vec<_>>>()
        };
        let Some(query) = filter.query.as_deref() else {
            return run(Plan::Scan, None);
        };
        // A user's own rows are few enough to test one by one.
        if filter.username.is_some() {
            return run(Plan::Test { window: None }, None);
        }
        let wanted = filter
            .recent_completed
            .map(|limit| (limit, u64::from(limit) + u64::from(filter.completed_offset)));
        if let Some((limit, wanted)) = wanted
            && wanted <= u64::from(PROBE_WINDOW)
            && filter.completed != CompletedFilter::None
        {
            let window = Some(PROBE_WINDOW);
            let rows = run(Plan::Test { window }, None)?;
            if rows.iter().filter(|t| t.state.is_complete()).count() >= limit as usize {
                return Ok(rows);
            }
        }
        let matches = Matches::find(db, direction, filter.include_removed, query)?;
        let plan = matches.plan(
            listed(db, direction, filter.include_removed)?,
            wanted.map(|(_, wanted)| wanted),
        );
        run(plan, Some(&matches))
    })
    .await
}

/// The first `limit` rows of the unpaged list without a text filter, and the `after` of the
/// next part unless the list has ended.
pub(super) async fn list_part(
    db: &Database,
    direction: TransferDirection,
    filter: ListFilter,
    limit: usize,
) -> anyhow::Result<(Vec<Transfer>, Option<i64>)> {
    db.call(move |db| {
        let (mut sql, mut params) = filter.sql(direction, Plan::Scan);
        sql.push_str(" LIMIT :limit");
        params.push((":limit", Value::Integer(limit as i64)));
        let mut last = None;
        let rows = db
            .prepare_cached(&sql)?
            .query_map(named(&params).as_slice(), |row| {
                last = Some(row.get("seq")?);
                transfer(row)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next = last.filter(|_| rows.len() == limit);
        Ok((rows, next))
    })
    .await
}

/// How many transfers the list holds per state, and their size. Without a text filter this
/// reads the per-list or per-user counts maintained by triggers.
pub(super) async fn summary(
    db: &Database,
    direction: TransferDirection,
    filter: ListFilter,
) -> anyhow::Result<Vec<TransferStateCount>> {
    db.call(move |db| {
        let rows: Vec<(u32, u64, u64)> = match (&filter.username, &filter.query) {
            (None, None) => db
                .prepare_cached(
                    "SELECT state, SUM(files), SUM(bytes) FROM transfer_list_counts
                 WHERE direction = ?1 AND (?2 OR removed = 0) GROUP BY state",
                )?
                .query_map(
                    params![direction_name(direction), filter.include_removed],
                    |row| row.try_into(),
                )?
                .collect::<rusqlite::Result<_>>()?,
            (Some(user), None) => db
                .prepare_cached(
                    "SELECT state, SUM(files), SUM(bytes) FROM transfer_user_counts
                 WHERE username = ?1 AND direction = ?2 AND (?3 OR removed = 0) GROUP BY state",
                )?
                .query_map(
                    params![user, direction_name(direction), filter.include_removed],
                    |row| row.try_into(),
                )?
                .collect::<rusqlite::Result<_>>()?,
            (None, Some(query)) => {
                let matches = Matches::find(db, direction, filter.include_removed, query)?;
                matched_summary(db, direction, filter.include_removed, &matches)?
            }
            (Some(_), Some(_)) => {
                // As in list(), test just this user's indexed rows. Resolving all
                // matching files first would scan unrelated users' paths.
                let (base, params) = filter.base(direction, Plan::Test { window: None });
                db.prepare_cached(&format!(
                    "SELECT state, COUNT(*), SUM(size) FROM transfer_details {base} GROUP BY state"
                ))?
                .query_map(named(&params).as_slice(), |row| row.try_into())?
                .collect::<rusqlite::Result<_>>()?
            }
        };
        // Several stored bit patterns can mean one state.
        let mut states = std::collections::BTreeMap::<TransferState, (u64, u64)>::new();
        for (bits, files, bytes) in rows.into_iter().filter(|(_, files, _)| *files > 0) {
            let total = states.entry(state_from_bits(bits)).or_default();
            total.0 += files;
            total.1 += bytes;
        }
        Ok(states
            .into_iter()
            .map(|(state, (files, bytes))| TransferStateCount {
                state,
                files,
                bytes,
            })
            .collect())
    })
    .await
}

/// One side of the text filter: the files or the users.
struct Side {
    column: &'static str,
    counts: &'static str,
}

const FILES: Side = Side {
    column: "file_id",
    counts: "transfer_file_counts",
};
const USERS: Side = Side {
    column: "username",
    counts: "transfer_user_counts",
};

/// Per-state counts of the rows of the [`Matches`] (the rows of matched files and of matched
/// users), in whichever of these ways looks up the fewest rows by index:
///
/// - one side's counts, plus the other side's rows that the first does not hold;
/// - every listed row's counts, less the rows of one side's unmatched keys that the other
///   side does not hold (when nearly everything matches).
///
/// When each way looks up too many, every listed row is tested instead.
fn matched_summary(
    db: &Connection,
    direction: TransferDirection,
    include_removed: bool,
    matches: &Matches,
) -> rusqlite::Result<Vec<(u32, u64, u64)>> {
    let listed = listed(db, direction, include_removed)?;
    let sides = [
        (&FILES, &matches.files, matches.file_rows),
        (&USERS, &matches.users, matches.user_rows),
    ];
    // (whether to subtract the unmatched keys' rows from every listed row, the side looked
    // up, the rows looked up)
    let (complement, looked_up, rows) = [
        (false, 1, sides[1].2),
        (false, 0, sides[0].2),
        (true, 0, listed.saturating_sub(sides[0].2)),
        (true, 1, listed.saturating_sub(sides[1].2)),
    ]
    .into_iter()
    .min_by_key(|way| way.2)
    .expect("ways");
    let direction = direction_name(direction);
    let mut totals = std::collections::BTreeMap::<u32, (i64, i64)>::new();
    let mut add = |sql: &str, params: &[(&str, &dyn rusqlite::ToSql)], sign: i64| {
        let mut statement = db.prepare_cached(sql)?;
        let mut rows = statement.query(params)?;
        while let Some(row) = rows.next()? {
            let total = totals.entry(row.get(0)?).or_default();
            total.0 += sign * row.get::<_, i64>(1)?;
            total.1 += sign * row.get::<_, i64>(2)?;
        }
        rusqlite::Result::<()>::Ok(())
    };
    if rows.saturating_mul(Matches::LOOKUP_COST) > listed {
        add(
            "SELECT state, COUNT(*), SUM(size) FROM transfers
             WHERE direction = :direction AND (:removed OR NOT removed)
                 AND (+file_id IN rarray(:files) OR +username IN rarray(:users)) GROUP BY state",
            &[
                (":direction", &direction),
                (":removed", &include_removed),
                (":files", &matches.files),
                (":users", &matches.users),
            ],
            1,
        )?;
    } else {
        let (side, keys, _) = sides[looked_up];
        let (other, other_keys, _) = sides[1 - looked_up];
        let (counts, keys, sign) = if complement {
            // The listed keys of the side that did not match.
            let unmatched = db
                .prepare_cached(&format!(
                    "SELECT {0} FROM {1} WHERE direction = ?1 AND (?2 OR removed = 0)
                             AND {0} NOT IN rarray(?3) GROUP BY {0}",
                    side.column, side.counts
                ))?
                .query_map(params![direction, include_removed, keys], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<Value>>>()?;
            ("transfer_list_counts", Rc::new(unmatched), -1)
        } else {
            (other.counts, Rc::clone(keys), 1)
        };
        let mut params: Vec<(&str, &dyn rusqlite::ToSql)> =
            vec![(":direction", &direction), (":removed", &include_removed)];
        let only_counted = if complement {
            String::new()
        } else {
            params.push((":other", other_keys));
            format!(" AND {} IN rarray(:other)", other.column)
        };
        add(
            &format!(
                "SELECT state, SUM(files), SUM(bytes) FROM {counts}
                 WHERE direction = :direction AND (:removed OR removed = 0){only_counted}
                 GROUP BY state"
            ),
            &params,
            1,
        )?;
        add(
            &format!(
                "SELECT state, COUNT(*), SUM(size) FROM transfers
                 WHERE {} IN rarray(:keys) AND direction = :direction
                     AND (:removed OR NOT removed) AND {} NOT IN rarray(:other) GROUP BY state",
                side.column, other.column
            ),
            &[
                (":direction", &direction),
                (":removed", &include_removed),
                (":keys", &keys),
                (":other", other_keys),
            ],
            sign,
        )?;
    }
    Ok(totals
        .into_iter()
        .map(|(state, (files, bytes))| (state, files.max(0) as u64, bytes.max(0) as u64))
        .collect())
}

pub(super) async fn find(
    db: &Database,
    direction: TransferDirection,
    id: String,
) -> anyhow::Result<Option<Transfer>> {
    db.call(move |db| {
        db.prepare_cached(select!("WHERE id = ?1 AND direction = ?2"))?
            .query_row(params![key(&id), direction_name(direction)], transfer)
            .optional()
    })
    .await
}

pub(super) async fn set_position(db: &Database, id: String, position: u32) -> anyhow::Result<()> {
    db.call(move |db| {
        db.execute(
            "UPDATE transfers SET place_in_queue = ?2 WHERE id = ?1",
            params![key(&id), position],
        )
    })
    .await?;
    Ok(())
}

/// Removes one transfer, or every completed one, from the list. Returns the ids removed.
pub(super) async fn remove(
    db: &Database,
    dir: TransferDirection,
    id: Option<String>,
) -> anyhow::Result<Vec<String>> {
    db.call(move |db| {
        let id_of = |row: &Row<'_>| self::id(row, 0);
        match id {
            Some(id) => db
                .prepare_cached("UPDATE transfers SET removed = 1 WHERE id = ?1 AND direction = ?2 RETURNING id")?
                .query_map(params![key(&id), direction_name(dir)], id_of)?
                .collect(),
            None => db
                .prepare_cached("UPDATE transfers SET removed = 1 WHERE direction = ?1 AND NOT removed AND (state & 16) != 0 RETURNING id")?
                .query_map([direction_name(dir)], id_of)?
                .collect(),
        }
    })
    .await
}

pub(super) async fn create_batch(db: &Database, batch: Batch) -> anyhow::Result<bool> {
    db.call(move |db| {
        Ok(db.execute("INSERT INTO transfer_batches (id, search_id, username, created_at, destination, external_id)\n            VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(id) DO NOTHING",
            params![batch.id, batch.search_id, batch.username, rfc3339(batch.created_at), batch.destination, batch.external_id])? != 0)
    }).await
}

pub(super) async fn batch(db: &Database, id: String) -> anyhow::Result<Option<Batch>> {
    db.call(move |db| {
        let Some(mut batch) = batch_metadata(db, &id)? else {
            return Ok(None);
        };
        let mut stmt = db.prepare_cached(select!("WHERE batch_id = ?1 ORDER BY seq"))?;
        batch.transfers = stmt
            .query_map([id], transfer)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(batch))
    })
    .await
}

pub(super) async fn batch_info(db: &Database, id: String) -> anyhow::Result<Option<Batch>> {
    db.call(move |db| batch_metadata(db, &id)).await
}

fn batch_metadata(db: &Connection, id: &str) -> rusqlite::Result<Option<Batch>> {
    db.query_row("SELECT id, search_id, username, created_at, destination, external_id FROM transfer_batches WHERE id = ?1", [id], |row| Ok(Batch {
        id: row.get(0)?, search_id: row.get(1)?, username: row.get(2)?,
        created_at: text_date(row, 3)?.ok_or(rusqlite::Error::InvalidQuery)?, transfers: Vec::new(),
        destination: row.get(4)?, external_id: row.get(5)?,
    })).optional()
}

/// Removes completed transfers older than the retention rules allow from the list.
/// Returns the ids removed.
pub(super) async fn prune(db: &Database, r: &RetentionConfig) -> anyhow::Result<Vec<String>> {
    let rules = [
        (
            "Download",
            [
                r.downloads_succeeded,
                r.downloads_cancelled,
                r.downloads_errored,
                r.downloads_failed,
            ],
        ),
        (
            "Upload",
            [
                r.uploads_succeeded,
                r.uploads_cancelled,
                r.uploads_errored,
                r.uploads_failed,
            ],
        ),
    ];
    db.call(move |db| {
        let tx = db.transaction()?;
        let now = Timestamp::now();
        let mut removed = Vec::new();
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE transfers SET removed = 1 WHERE direction = ?1 AND state = ?2
                AND NOT removed AND ended_at <= ?3 RETURNING id",
            )?;
            for (direction, [succeeded, cancelled, errored, failed]) in rules {
                for (state, age) in [
                    (48, succeeded),
                    (80, cancelled),
                    (272, errored),
                    (144, failed),
                    (528, failed),
                    (1040, failed),
                ] {
                    let Some(cutoff) = age.and_then(|age| now.checked_sub(age).ok()) else {
                        continue;
                    };
                    for id in stmt
                        .query_map(params![direction, state, timestamp(cutoff)], |row| {
                            self::id(row, 0)
                        })?
                    {
                        removed.push(id?);
                    }
                }
            }
        }
        tx.commit()?;
        Ok(removed)
    })
    .await
}

/// Deletes rows removed from the list more than [`PURGE_AFTER`] ago, keeping their totals
/// in the report rollups (the delete triggers skip rows marked `removed = 2`). Returns
/// how many were deleted.
pub(super) async fn purge(db: &Database) -> anyhow::Result<usize> {
    let cutoff = Timestamp::now() - PURGE_AFTER;
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.prepare_cached("UPDATE transfers SET removed = 2 WHERE removed AND ended_at < ?1")?
            .execute([timestamp(cutoff)])?;
        // `removed AND ended_at < ?1` keeps both statements to a range of
        // `ix_transfers_removed` (the planner does not infer `removed` from `removed = 2`);
        // without the bound, every minute reads every removed row. At most
        // `PURGE_BATCH` rows go per call, so a large clear-out ages out over a few
        // minutes instead of holding the writer for seconds; the rest stay marked.
        let deleted = tx
            .prepare_cached(
                "DELETE FROM transfers WHERE rowid IN (SELECT rowid FROM transfers
                WHERE removed AND ended_at < ?1 AND removed = 2 LIMIT ?2)",
            )?
            .execute(params![timestamp(cutoff), PURGE_BATCH])?;
        tx.commit()?;
        Ok(deleted)
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::transfers::new_transfer;

    fn download(file: &str, size: u64) -> Transfer {
        new_transfer(TransferDirection::Download, "peer", file.into(), size, None)
    }

    fn upload(user: &str, file: &str, size: u64) -> Transfer {
        new_transfer(TransferDirection::Upload, user, file.into(), size, None)
    }

    /// The text filter's results as the filter defined them, testing every row.
    fn reference(
        db: &Connection,
        direction: TransferDirection,
        filter: &ListFilter,
    ) -> (Vec<String>, Vec<(u32, u64, u64)>) {
        let query = filter.query.clone().unwrap();
        let unfiltered = ListFilter {
            query: None,
            ..filter.clone()
        };
        let (base, mut params) = unfiltered.base(direction, Plan::Scan);
        let base = format!("{base} AND {}", text_test!());
        params.push((":query", Value::Text(query)));
        let ListFilter {
            recent_completed: limit,
            completed_offset: offset,
            ..
        } = *filter;
        let columns = select!("");
        let list = match limit {
            Some(limit) => format!(
                "{columns}{base} AND (state & 16) = 0 UNION ALL SELECT * FROM ({columns}{base}
                 AND (state & 16) != 0 ORDER BY ended_at DESC, seq DESC LIMIT {limit} OFFSET {offset})"
            ),
            None => format!("{columns}{base} ORDER BY seq"),
        };
        let ids = db
            .prepare(&list)
            .unwrap()
            .query_map(named(&params).as_slice(), |row| id(row, 0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let summary = db
            .prepare(&format!(
                "SELECT state, COUNT(*), SUM(size) FROM transfer_details {base} GROUP BY state"
            ))
            .unwrap()
            .query_map(named(&params).as_slice(), |row| row.try_into())
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (ids, summary)
    }

    /// The text filter returns what testing every row returns, whichever way it takes:
    /// queries matching a few rows, nearly all rows, many users or many files, text with
    /// a separator or `LIKE` wildcards, removed rows and one user's rows.
    #[tokio::test]
    async fn text_filter_matches_testing_every_row() {
        let db = Database::open(Path::new(":memory:"), MIGRATIONS).unwrap();
        for i in 0..400_u64 {
            let user = format!(
                "{}user{}",
                ["Ann", "bob", "Cé_", "dan%"][i as usize % 4],
                i % 37
            );
            // Some outside `music`, and some artists in `Band` folders: queries that
            // match every user but not every file, or half of each.
            let file = format!(
                "{}\\{} {}\\Album_{}\\{:02} Track.flac",
                if i % 10 == 0 { "other" } else { "music" },
                if i % 7 < 3 { "Band" } else { "Artist" },
                i % 7,
                i % 13,
                i % 41
            );
            let mut t = upload(&user, &file, i);
            insert(&db, vec![t.clone()]).await.unwrap();
            if i % 5 != 0 {
                t.state = [TransferState::Succeeded, TransferState::Errored][i as usize % 2];
                t.ended_at =
                    Some(Timestamp::from_second(1_700_000_000 + (i * 7919 % 400) as i64).unwrap());
                t.removed = i % 11 == 0;
                save(&db, vec![t.clone()]).await.unwrap();
            }
        }
        let queries = [
            "zzz",
            "us",
            "n",
            "ann",
            "user3",
            "user1",
            "artist 3",
            "album_1",
            "\\album_1",
            "k\\",
            "t",
            "a",
            "e",
            "_",
            "%",
            "é",
            "flac",
            "!",
        ];
        for query in queries {
            for (include_removed, username, recent, offset) in [
                (false, None, Some(20), 0),
                (false, None, Some(20), 40),
                (true, None, None, 0),
                (false, Some("bobuser1"), Some(5), 0),
                (true, Some("dan%user3"), None, 0),
            ] {
                let filter = ListFilter {
                    include_removed,
                    username: username.map(Into::into),
                    recent_completed: recent,
                    completed_offset: offset,
                    query: Some(query.into()),
                    ..ListFilter::default()
                };
                let listed = list(&db, TransferDirection::Upload, filter.clone())
                    .await
                    .unwrap();
                let counted = summary(&db, TransferDirection::Upload, filter.clone())
                    .await
                    .unwrap();
                let check = filter.clone();
                let (ids, expected) = db
                    .call(move |db| Ok(reference(db, TransferDirection::Upload, &check)))
                    .await
                    .unwrap();
                let context = format!("{query:?} {filter:?}");
                assert_eq!(
                    listed.into_iter().map(|t| t.id).collect::<Vec<_>>(),
                    ids,
                    "{context}"
                );
                let mut states = std::collections::BTreeMap::<TransferState, (u64, u64)>::new();
                for (bits, files, bytes) in expected {
                    let total = states.entry(state_from_bits(bits)).or_default();
                    total.0 += files;
                    total.1 += bytes;
                }
                let expected: Vec<_> = states
                    .into_iter()
                    .map(|(state, (files, bytes))| TransferStateCount {
                        state,
                        files,
                        bytes,
                    })
                    .collect();
                assert_eq!(counted, expected, "{context}");
            }
        }
        // The counts follow deletes too.
        db.call(|db| db.execute("DELETE FROM transfers WHERE rowid % 3 = 0", []))
            .await
            .unwrap();
        let (files, users): (i64, i64) = db
            .call(|db| {
                db.query_row(
                    "SELECT (SELECT SUM(files) FROM transfer_file_counts),
                        (SELECT SUM(files) FROM transfer_user_counts)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .unwrap();
        assert_eq!((files, users), (267, 267));
    }

    #[tokio::test]
    #[ignore = "benchmark"]
    async fn user_summary_benchmark() {
        let db = Database::open(Path::new(":memory:"), MIGRATIONS).unwrap();
        let rows = (0..20_000)
            .map(|i| {
                upload(
                    &format!("peer{}", i % 1000),
                    &format!("music\\track{i}.flac"),
                    10,
                )
            })
            .collect();
        insert(&db, rows).await.unwrap();
        let filter = ListFilter {
            query: Some("flac".into()),
            username: Some("peer10".into()),
            ..ListFilter::default()
        };
        let started = std::time::Instant::now();
        for _ in 0..30 {
            let counts = summary(&db, TransferDirection::Upload, filter.clone())
                .await
                .unwrap();
            assert_eq!(counts[0].files, 20);
        }
        println!("30 user summaries in {:?}", started.elapsed());
    }

    /// Times inserting uploads one at a time and saving four state changes of each, as a
    /// transfer goes from queued to done, on a copy of a real database:
    /// `SLSKR_BENCH_DB=<copy> cargo test --release -p slskr write_benchmark -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "benchmark"]
    async fn write_benchmark() {
        use std::time::{Duration, Instant};
        let path = std::env::var("SLSKR_BENCH_DB").expect("SLSKR_BENCH_DB");
        let db = Database::open(Path::new(&path), MIGRATIONS).unwrap();
        let (mut inserting, mut saving) = (Duration::ZERO, Duration::ZERO);
        const N: usize = 2000;
        for i in 0..N {
            let mut t = upload(
                &format!("bench{}", i % 50),
                &format!("music\\Bench {}\\{i:04} track.flac", i % 200),
                1000,
            );
            let started = Instant::now();
            insert(&db, vec![t.clone()]).await.unwrap();
            inserting += started.elapsed();
            for state in [
                TransferState::Initializing,
                TransferState::InProgress,
                TransferState::Succeeded,
            ] {
                t.state = state;
                t.ended_at = state.is_complete().then(Timestamp::now);
                let started = Instant::now();
                save(&db, vec![t.clone()]).await.unwrap();
                saving += started.elapsed();
            }
            t.removed = true;
            let started = Instant::now();
            save(&db, vec![t]).await.unwrap();
            saving += started.elapsed();
        }
        println!(
            "insert {:.1?}/op, save {:.1?}/op",
            inserting / N as u32,
            saving / (4 * N) as u32
        );
    }

    /// Compares the text filter with [`reference`] on a copy of a real database, timing
    /// both: `SLSKR_BENCH_DB=<copy of transfers.db> cargo test --release -p slskr
    /// text_filter_benchmark -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "benchmark"]
    async fn text_filter_benchmark() {
        use std::time::Instant;
        let path = std::env::var("SLSKR_BENCH_DB").expect("SLSKR_BENCH_DB");
        let db = Database::open(Path::new(&path), MIGRATIONS).unwrap();
        let queries = [
            "zzzqqq", "sophie", "kevin", "music\\", "flac", "a", "_", "%", "!",
        ];
        for query in queries {
            let filter = ListFilter {
                recent_completed: Some(200),
                query: Some(query.into()),
                ..ListFilter::default()
            };
            let started = Instant::now();
            let listed = list(&db, TransferDirection::Upload, filter.clone())
                .await
                .unwrap();
            let list_time = started.elapsed();
            let started = Instant::now();
            let counted = summary(&db, TransferDirection::Upload, filter.clone())
                .await
                .unwrap();
            let summary_time = started.elapsed();
            let started = Instant::now();
            let found = db
                .call(move |db| {
                    let started = Instant::now();
                    let matches = Matches::find(db, TransferDirection::Upload, false, query)?;
                    Ok((started.elapsed(), matches.file_rows, matches.user_rows))
                })
                .await
                .unwrap();
            let check = filter.clone();
            let (ids, rows) = db
                .call(move |db| Ok(reference(db, TransferDirection::Upload, &check)))
                .await
                .unwrap();
            let reference_time = started.elapsed();
            assert_eq!(
                listed.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                ids,
                "{query}"
            );
            let mut expected = std::collections::BTreeMap::<TransferState, (u64, u64)>::new();
            for (bits, files, bytes) in rows {
                let total = expected.entry(state_from_bits(bits)).or_default();
                total.0 += files;
                total.1 += bytes;
            }
            let expected: Vec<_> = expected
                .into_iter()
                .map(|(state, (files, bytes))| TransferStateCount {
                    state,
                    files,
                    bytes,
                })
                .collect();
            assert_eq!(counted, expected, "{query}");
            println!(
                "{query:>8}: list {list_time:>10.2?} summary {summary_time:>10.2?} \
                 (matching {:>9.2?}, {} file rows, {} user rows) reference {reference_time:.2?}",
                found.0, found.1, found.2
            );
        }
    }

    #[tokio::test]
    async fn text_times_become_nanoseconds_keeping_rows_order_and_chart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transfers.db");
        let integer_times = position(include_str!("migrations/integer_times.sql"));
        drop(Database::open(&path, &MIGRATIONS[..integer_times]).unwrap());
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "INSERT INTO transfers (rowid, id, username, direction, filename, size, state,
                     requested_at, enqueued_at, started_at, ended_at, next_attempt_at) VALUES
                 (7, 'b', 'peer', 'Download', 'b', 5, 48, '2026-01-01T00:00:00Z',
                  '2026-01-01T00:00:01.5Z', '2026-01-01T01:00:02.000000001+01:00',
                  '2026-01-01T00:59:59.999999999Z', NULL),
                 (3, 'a', 'peer', 'Download', 'a', 9, 2050, '2026-01-01T00:00:00.123Z',
                  NULL, NULL, NULL, '2026-01-02T00:00:00.000000000Z');",
            )
            .unwrap();
        let chart = |connection: &Connection| {
            connection
                .query_row(
                    "SELECT group_concat(hour || ':' || bytes || ':' || files) FROM transfer_chart_hours",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap()
        };
        let before = chart(&connection);
        drop(connection);

        let db = Database::open(&path, MIGRATIONS).unwrap();
        let at = |text: &str| timestamp(text.parse().unwrap());
        // rowid, id, then requested, enqueued, started, ended and next attempt.
        type Row = (
            i64,
            String,
            i64,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
        );
        let rows: Vec<Row> = db
            .call(|db| {
                db.prepare("SELECT rowid, id, requested_at, enqueued_at, started_at, ended_at, next_attempt_at FROM transfers ORDER BY rowid")?
                    .query_map([], |row| row.try_into())?
                    .collect()
            })
            .await
            .unwrap();
        assert_eq!(
            rows,
            [
                (
                    3,
                    "a".into(),
                    at("2026-01-01T00:00:00.123Z"),
                    None,
                    None,
                    None,
                    Some(at("2026-01-02T00:00:00Z"))
                ),
                (
                    7,
                    "b".into(),
                    at("2026-01-01T00:00:00Z"),
                    Some(at("2026-01-01T00:00:01.5Z")),
                    Some(at("2026-01-01T00:00:02.000000001Z")),
                    Some(at("2026-01-01T00:59:59.999999999Z")),
                    None,
                ),
            ]
        );
        let after = db.call(move |db| Ok(chart(db))).await.unwrap();
        assert_eq!(after, before, "chart hours are kept");

        // The recreated triggers keep the chart in step with later changes.
        let found = find(&db, TransferDirection::Download, "b".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            found.ended_at,
            Some("2026-01-01T00:59:59.999999999Z".parse().unwrap())
        );
        db.call(|db| db.execute("DELETE FROM transfers WHERE id = 'b'", []))
            .await
            .unwrap();
        let hours = db.call(|db| {
            db.query_row("SELECT count(*) FROM transfer_chart_hours", [], |row| {
                row.get::<_, i64>(0)
            })
        });
        assert_eq!(hours.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn preserves_delayed_retries_and_recovers_interrupted_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transfers.db");
        let db = Database::open(&path, MIGRATIONS).unwrap();
        let mut retry = download("album\\retry", 5);
        let mut live = download("album\\live", 7);
        let mut upload = upload("peer", "album\\upload", 9);
        insert(&db, vec![retry.clone(), live.clone(), upload.clone()])
            .await
            .unwrap();
        let scheduled = Timestamp::now() + jiff::SignedDuration::from_mins(1);
        retry.attempts = 2;
        retry.next_attempt_at = Some(scheduled);
        retry.bytes_transferred = 2;
        live.attempts = 2;
        live.state = TransferState::InProgress;
        upload.started_at = Some(Timestamp::now());
        upload.state = TransferState::InProgress;
        save(&db, vec![retry, live, upload.clone()]).await.unwrap();
        drop(db);

        let db = Database::open(&path, MIGRATIONS).unwrap();
        let Recovered {
            history,
            downloads: pending,
            uploads,
        } = initialize(&db).await.unwrap();
        // The interrupted upload is queued again rather than counted as a failure.
        assert!(history.is_empty());
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].id, upload.id);
        assert_eq!(uploads[0].state, TransferState::QueuedLocally);
        assert_eq!(uploads[0].started_at, None);
        assert_eq!(uploads[0].ended_at, None);
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].next_attempt_at, Some(scheduled));
        assert_eq!(pending[0].attempts, 2);
        assert_eq!(pending[0].bytes_transferred, 2);
        assert_eq!(pending[1].state, TransferState::QueuedLocally);
        assert_eq!(pending[1].attempts, 1);
        assert!(pending[1].next_attempt_at.is_some());
        assert_eq!(initialize(&db).await.unwrap().downloads[1].attempts, 1);
    }

    #[tokio::test]
    async fn requeues_uploads_in_order_and_aborts_removed_ones() {
        let db = Database::open(Path::new(":memory:"), MIGRATIONS).unwrap();
        let upload = |name: &str| upload("peer", &format!("album\\{name}"), 9);
        let (first, second, removed, done) =
            (upload("one"), upload("two"), upload("gone"), upload("done"));
        insert(
            &db,
            vec![first.clone(), second.clone(), removed.clone(), done.clone()],
        )
        .await
        .unwrap();
        db.call({
            let (removed, done) = (removed.id.clone(), done.id.clone());
            move |db| {
                db.execute(
                    "UPDATE transfers SET removed = 1 WHERE id = ?1",
                    [key(&removed)],
                )?;
                db.execute(
                    "UPDATE transfers SET state = 48, started_at = ?2, ended_at = ?2 WHERE id = ?1",
                    params![key(&done), timestamp(Timestamp::now())],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let recovered = initialize(&db).await.unwrap();
        let ids: Vec<_> = recovered.uploads.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, [first.id.as_str(), second.id.as_str()]);
        assert_eq!(recovered.history.len(), 1);
        let started = &recovered.history[0];
        assert_eq!((started.username.as_str(), started.size), ("peer", 9));
        assert!(started.succeeded);
        let gone = find(&db, TransferDirection::Upload, removed.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gone.state, TransferState::Aborted);
    }

    #[tokio::test]
    async fn batch_members_and_history_remain_after_soft_removal() {
        let db = Database::open(Path::new(":memory:"), MIGRATIONS).unwrap();
        let b = Batch {
            id: "batch-id".into(),
            search_id: None,
            username: "peer".into(),
            created_at: Timestamp::now(),
            transfers: Vec::new(),
            destination: Some("folder".into()),
            external_id: Some("record".into()),
        };
        assert!(create_batch(&db, b.clone()).await.unwrap());
        assert!(!create_batch(&db, b.clone()).await.unwrap());
        let mut t = new_transfer(
            TransferDirection::Download,
            "peer",
            "album\\file".into(),
            4,
            Some(b.id.clone()),
        );
        insert(&db, vec![t.clone()]).await.unwrap();
        t.state = TransferState::Succeeded;
        t.bytes_transferred = t.size;
        save(&db, vec![t.clone()]).await.unwrap();
        remove(&db, TransferDirection::Download, None)
            .await
            .unwrap();
        assert!(
            list(&db, TransferDirection::Download, ListFilter::default())
                .await
                .unwrap()
                .is_empty()
        );
        let batch = batch(&db, b.id).await.unwrap().unwrap();
        assert_eq!(batch.destination, b.destination);
        assert_eq!(batch.external_id, b.external_id);
        let transfers = batch.transfers;
        assert_eq!(transfers[0].id, t.id);
        assert!(transfers[0].removed);
    }

    #[tokio::test]
    async fn folder_root_survives_restart_and_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transfers.db");
        // A database written before folder downloads gains the column empty.
        let db = Database::open(&path, &MIGRATIONS[..1]).unwrap();
        db.call(|db| {
            db.execute(
                "INSERT INTO transfers (id, username, direction, filename, size, state, requested_at)
                    VALUES ('old', 'peer', 'Download', 'a\\b', 1, 2050, '2026-01-01T00:00:00Z')",
                [],
            )
        })
        .await
        .unwrap();
        drop(db);

        let db = Database::open(&path, MIGRATIONS).unwrap();
        let mut t = download(r"@@music\Album\CD1\01.flac", 5);
        t.root = Some(r"@@music\Album".into());
        insert(&db, vec![t.clone()]).await.unwrap();
        t.attempts = 1;
        t.state = TransferState::InProgress;
        save(&db, vec![t.clone()]).await.unwrap();
        drop(db);

        let db = Database::open(&path, MIGRATIONS).unwrap();
        let pending = initialize(&db).await.unwrap().downloads;
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].id, "old");
        assert_eq!(pending[0].root, None);
        let recovered = &pending[1];
        assert_eq!(recovered.root, t.root);
        let cfg = slskr_types::config::Config::default();
        let layout = super::super::destination::derive(&cfg, &t, None, None);
        assert_eq!(layout, Path::new("Album/CD1"));
        assert_eq!(
            super::super::destination::derive(&cfg, recovered, None, None),
            layout
        );
        let found = find(&db, TransferDirection::Download, t.id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.root, t.root);
    }

    #[tokio::test]
    async fn completed_transfers_page_and_filter_and_the_summary_counts_them_all() {
        let db = Database::open(Path::new(":memory:"), MIGRATIONS).unwrap();
        let start = Timestamp::now();
        let mut rows = Vec::new();
        for i in 0..6_i64 {
            let user = if i % 2 == 0 { "alice" } else { "Bob" };
            let mut t = upload(user, &format!("music\\Album {i}\\track.flac"), 10);
            insert(&db, vec![t.clone()]).await.unwrap();
            if i < 5 {
                t.state = if i == 4 {
                    TransferState::Errored
                } else {
                    TransferState::Succeeded
                };
                t.ended_at = Some(start + jiff::SignedDuration::from_secs(i));
                save(&db, vec![t.clone()]).await.unwrap();
            }
            rows.push(t);
        }
        let names = |list: Vec<Transfer>| {
            list.into_iter()
                .map(|t| t.filename[12..13].to_owned())
                .collect::<String>()
        };
        let page = |offset, completed, query: Option<&str>| {
            list(
                &db,
                TransferDirection::Upload,
                ListFilter {
                    recent_completed: Some(2),
                    completed_offset: offset,
                    completed,
                    query: query.map(Into::into),
                    ..ListFilter::default()
                },
            )
        };
        for (offset, completed, query, expected) in [
            // The active one, then two completed ones per page, newest first.
            (0, CompletedFilter::All, None, "543"),
            (2, CompletedFilter::All, None, "521"),
            (4, CompletedFilter::All, None, "50"),
            (0, CompletedFilter::Succeeded, None, "532"),
            (0, CompletedFilter::Failed, None, "54"),
            (0, CompletedFilter::None, None, "5"),
            // Text matches the user or the file name, either case (the API lowers it).
            (0, CompletedFilter::All, Some("bob"), "531"),
            (0, CompletedFilter::All, Some("album 2"), "2"),
        ] {
            let listed = page(offset, completed, query).await.unwrap();
            assert_eq!(names(listed), expected, "{offset} {completed:?} {query:?}");
        }

        let bob = |include_removed| {
            summary(
                &db,
                TransferDirection::Upload,
                ListFilter {
                    username: Some("Bob".into()),
                    include_removed,
                    ..ListFilter::default()
                },
            )
        };
        let summary = |query: Option<&str>, include_removed| {
            summary(
                &db,
                TransferDirection::Upload,
                ListFilter {
                    include_removed,
                    query: query.map(Into::into),
                    ..ListFilter::default()
                },
            )
        };
        let count = |state, files| TransferStateCount {
            state,
            files,
            bytes: files * 10,
        };
        assert_eq!(
            summary(None, false).await.unwrap(),
            [
                count(TransferState::QueuedLocally, 1),
                count(TransferState::Succeeded, 4),
                count(TransferState::Errored, 1)
            ]
        );
        assert_eq!(
            summary(Some("bob"), false).await.unwrap(),
            [
                count(TransferState::QueuedLocally, 1),
                count(TransferState::Succeeded, 2)
            ]
        );
        let before = bob(false).await.unwrap();
        assert_eq!(before, summary(Some("bob"), false).await.unwrap());
        // Removing and deleting rows keeps the counts in step.
        remove(&db, TransferDirection::Upload, None).await.unwrap();
        assert_eq!(
            summary(None, false).await.unwrap(),
            [count(TransferState::QueuedLocally, 1)]
        );
        assert_eq!(summary(None, true).await.unwrap().len(), 3);
        assert_eq!(bob(true).await.unwrap(), before);
        assert_eq!(
            bob(false).await.unwrap(),
            [count(TransferState::QueuedLocally, 1)]
        );
        db.call(|db| db.execute("DELETE FROM transfers", []))
            .await
            .unwrap();
        assert!(summary(None, true).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upload_backoff_is_saved_and_loaded_once() {
        let db = Database::open(Path::new(":memory:"), MIGRATIONS).unwrap();
        let last = Timestamp::from_second(1_700_000_000).unwrap();
        let records = vec![
            backoff::Saved {
                username: "peer".into(),
                filename: Some("music\\a.flac".into()),
                failures: 4,
                refusals: 0,
                aborts: 2,
                aborting_since: Some(last - jiff::SignedDuration::from_mins(5)),
                reached: 1234,
                last,
            },
            backoff::Saved {
                username: "peer".into(),
                filename: None,
                failures: 7,
                refusals: 3,
                aborts: 0,
                aborting_since: None,
                reached: 0,
                last,
            },
        ];
        save_backoff(&db, records.clone()).await.unwrap();
        let mut loaded = load_backoff(&db).await.unwrap();
        loaded.sort_by_key(|r| r.filename.is_none());
        assert_eq!(loaded, records);
        // Loading clears it: a later crash does not bring back what this run changed.
        assert!(load_backoff(&db).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn lists_filter_by_user_and_removals_report_their_ids() {
        let db = Database::open(Path::new(":memory:"), MIGRATIONS).unwrap();
        let upload = |user, file| upload(user, file, 1);
        let mut done = upload("alice", "a\\1");
        let live = upload("alice", "a\\2");
        let other = upload("bob", "b\\1");
        assert!(
            insert(&db, vec![done.clone(), live.clone(), other.clone()])
                .await
                .unwrap()
                .is_empty()
        );
        done.state = TransferState::Succeeded;
        done.ended_at = Some(Timestamp::now());
        save(&db, vec![done.clone()]).await.unwrap();

        let ids = |list: Vec<Transfer>| list.into_iter().map(|t| t.id).collect::<Vec<_>>();
        let list = |user: Option<&str>, recent: Option<u32>| {
            list(
                &db,
                TransferDirection::Upload,
                ListFilter {
                    username: user.map(Into::into),
                    recent_completed: recent,
                    ..ListFilter::default()
                },
            )
        };
        assert_eq!(ids(list(None, None).await.unwrap()).len(), 3);
        assert_eq!(
            ids(list(Some("alice"), None).await.unwrap()),
            vec![done.id.clone(), live.id.clone()]
        );
        assert_eq!(
            ids(list(Some("alice"), Some(0)).await.unwrap()),
            vec![live.id.clone()]
        );
        assert_eq!(
            ids(list(Some("alice"), Some(5)).await.unwrap()),
            vec![live.id.clone(), done.id.clone()]
        );
        assert_eq!(ids(list(None, Some(0)).await.unwrap()).len(), 2);
        assert!(list(Some("carol"), None).await.unwrap().is_empty());

        // Requesting the completed file again supersedes the finished transfer.
        let again = upload("alice", "a\\1");
        assert_eq!(
            insert(&db, vec![again.clone()]).await.unwrap(),
            vec![done.id.clone()]
        );
        assert_eq!(
            remove(&db, TransferDirection::Upload, Some(other.id.clone()))
                .await
                .unwrap(),
            vec![other.id.clone()]
        );
        assert!(
            remove(&db, TransferDirection::Upload, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            ids(list(None, None).await.unwrap()),
            vec![live.id.clone(), again.id]
        );
    }

    #[test]
    fn addresses_are_masked_and_ids_round_trip() {
        assert_eq!(
            mask_addresses("Failed to read 8 bytes from 83.21.240.32:50300: closed"),
            "Failed to read 8 bytes from <address>: closed"
        );
        assert_eq!(mask_addresses("to peer (10.0.0.1)"), "to peer (<address>)");
        assert_eq!(
            mask_addresses("Inactivity timeout of 60000 ms"),
            "Inactivity timeout of 60000 ms"
        );

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE ids (id BLOB)").unwrap();
        let uuid = Uuid::new_v4().hyphenated().to_string();
        for (given, stored_type) in [
            (uuid.as_str(), "blob"),
            ("legacy-id", "text"),
            // Not the canonical spelling, so kept as given.
            (&*uuid.to_uppercase(), "text"),
        ] {
            db.execute("DELETE FROM ids", []).unwrap();
            db.execute("INSERT INTO ids VALUES (?1)", [key(given)])
                .unwrap();
            let (read, kind): (String, String) = db
                .query_row("SELECT id, typeof(id) FROM ids", [], |row| {
                    Ok((id(row, 0)?, row.get(1)?))
                })
                .unwrap();
            assert_eq!((read.as_str(), kind.as_str()), (given, stored_type));
        }
    }

    #[tokio::test]
    async fn purge_deletes_old_removed_rows_but_keeps_their_report_hours() {
        let db = Database::open(Path::new(":memory:"), MIGRATIONS).unwrap();
        let rows = ["old-removed", "old-listed", "new-removed"]
            .map(|file| upload("peer", &format!("music\\{file}"), 10));
        insert(&db, rows.to_vec()).await.unwrap();
        let ended = rows.clone().map(|mut t| {
            let age_days = if t.filename.contains("old") { 40 } else { 1 };
            t.state = TransferState::Errored;
            t.error = Some("refused by 1.2.3.4:5".into());
            t.ended_at = Some(Timestamp::now() - jiff::SignedDuration::from_hours(24 * age_days));
            t.removed = t.filename.contains("removed");
            t
        });
        save(&db, ended.to_vec()).await.unwrap();
        let rollups = |db: &Database| {
            db.call(|db| {
                db.query_row(
                    "SELECT (SELECT SUM(files) FROM transfer_user_hours),
                        (SELECT SUM(files) FROM transfer_error_hours),
                        (SELECT group_concat(DISTINCT error) FROM transfer_error_hours)",
                    [],
                    |row| <(i64, i64, String)>::try_from(row),
                )
            })
        };
        let before = rollups(&db).await.unwrap();
        assert_eq!(before, (3, 3, "refused by <address>".into()));

        assert_eq!(purge(&db).await.unwrap(), 1);
        assert_eq!(rollups(&db).await.unwrap(), before);
        assert!(
            find(&db, TransferDirection::Upload, rows[0].id.clone())
                .await
                .unwrap()
                .is_none()
        );
        let kept = find(&db, TransferDirection::Upload, rows[1].id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.filename, "music\\old-listed");
        assert_eq!(kept.error.as_deref(), Some("refused by <address>"));
        assert_eq!(purge(&db).await.unwrap(), 0);
    }

    /// The index in [`MIGRATIONS`] of a migration.
    fn position(migration: &str) -> usize {
        MIGRATIONS.iter().position(|sql| *sql == migration).unwrap()
    }

    /// A database at the schema before `migration`, holding one upload per `(user, error)`
    /// that failed with that error. Returns its path, the open database and the uploads.
    async fn failed_before(
        dir: &Path,
        migration: &str,
        failures: &[(&str, &str)],
    ) -> (std::path::PathBuf, Database, Vec<Transfer>) {
        let path = dir.join("transfers.db");
        let old = Database::open(&path, &MIGRATIONS[..position(migration)]).unwrap();
        let mut rows: Vec<_> = (0..failures.len())
            .map(|i| {
                let user = failures[i].0;
                new_transfer(
                    TransferDirection::Upload,
                    user,
                    format!("music\\{i}.flac"),
                    10,
                    None,
                )
            })
            .collect();
        insert(&old, rows.clone()).await.unwrap();
        for (t, (_, error)) in rows.iter_mut().zip(failures) {
            t.state = TransferState::Errored;
            t.error = Some((*error).into());
            t.ended_at = Some(Timestamp::now());
        }
        save(&old, rows.clone()).await.unwrap();
        (path, old, rows)
    }

    /// The stored error texts, then the error each of `rows` reads back with.
    async fn errors(db: &Database, rows: &[Transfer]) -> (Vec<String>, Vec<String>) {
        let stored = db
            .call(|db| {
                let mut stmt = db.prepare("SELECT exception FROM transfer_errors ORDER BY 1")?;
                stmt.query_map([], |row| row.get(0))?.collect()
            })
            .await
            .unwrap();
        let mut read = Vec::new();
        for row in rows {
            let found = find(db, TransferDirection::Upload, row.id.clone());
            read.push(found.await.unwrap().unwrap().error.unwrap());
        }
        (stored, read)
    }

    #[tokio::test]
    async fn offline_errors_no_longer_name_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let (path, old, rows) = failed_before(
            dir.path(),
            include_str!("migrations/offline_errors.sql"),
            &[
                ("alice", "User alice appears to be offline"),
                ("alice", "User alice appears to be offline"),
                ("bob", "User bob appears to be offline"),
                ("bob", "refused"),
            ],
        )
        .await;
        let rollups = |db: &Database| {
            db.call(|db| {
                let mut stmt = db.prepare(
                    "SELECT error, username, SUM(files) FROM transfer_error_hours
                     GROUP BY error, username ORDER BY error, username",
                )?;
                stmt.query_map([], |row| row.try_into())?
                    .collect::<rusqlite::Result<Vec<(String, String, i64)>>>()
            })
        };
        // A purged transfer's count, which has no row left to move.
        old.call(|db| {
            db.execute(
                "INSERT INTO transfer_error_hours VALUES (0, 'Upload', 'User carol appears to be offline', 'carol', 3)",
                [],
            )
        })
        .await
        .unwrap();
        drop(old);

        let db = Database::open(&path, MIGRATIONS).unwrap();
        let (stored, read) = errors(&db, &rows).await;
        let offline = "User was offline";
        assert_eq!(stored, [offline, "refused"]);
        assert_eq!(read, [offline, offline, offline, "refused"]);
        let offline = |user: &str, files| (offline.to_owned(), user.to_owned(), files);
        assert_eq!(
            rollups(&db).await.unwrap(),
            [
                offline("alice", 2),
                offline("bob", 1),
                offline("carol", 3),
                ("refused".to_owned(), "bob".to_owned(), 1)
            ]
        );
        // The delete trigger finds the moved rows under the new message.
        db.call(|db| db.execute("DELETE FROM transfers", []))
            .await
            .unwrap();
        assert_eq!(rollups(&db).await.unwrap(), [offline("carol", 3)]);
    }

    #[tokio::test]
    async fn exception_names_are_dropped_and_their_errors_merged() {
        let dir = tempfile::tempdir().unwrap();
        let failures = [
            "TimeoutException: no answer",
            "System.TimeoutException: no answer",
            "ConnectionException: A: b",
            "A: b",
            "no name",
        ]
        .map(|error| ("peer", error));
        let migration = include_str!("migrations/error_messages.sql");
        let (path, old, rows) = failed_before(dir.path(), migration, &failures).await;
        let rollups = |db: &Database| {
            db.call(|db| {
                let mut stmt = db.prepare(
                    "SELECT error, SUM(files) FROM transfer_error_hours GROUP BY error ORDER BY error",
                )?;
                stmt.query_map([], |row| row.try_into())?
                    .collect::<rusqlite::Result<Vec<(String, i64)>>>()
            })
        };
        let rolled_up = rollups(&old).await.unwrap();
        assert_eq!(
            rolled_up,
            [
                ("A: b".to_owned(), 1),
                ("b".to_owned(), 1),
                ("no answer".to_owned(), 2),
                ("no name".to_owned(), 1)
            ]
        );
        drop(old);

        let db = Database::open(&path, MIGRATIONS).unwrap();
        let (stored, read) = errors(&db, &rows).await;
        assert_eq!(stored, ["A: b", "b", "no answer", "no name"]);
        assert_eq!(read, ["no answer", "no answer", "A: b", "b", "no name"]);
        // The rollups are unchanged, and the recreated delete trigger finds each row's key.
        assert_eq!(rollups(&db).await.unwrap(), rolled_up);
        db.call(|db| db.execute("DELETE FROM transfers", []))
            .await
            .unwrap();
        assert!(rollups(&db).await.unwrap().is_empty());
    }

    #[test]
    fn state_bits_round_trip() {
        for state in TransferState::ALL {
            assert_eq!(state_from_bits(state_to_bits(state)), state);
        }
        assert_eq!(state_from_bits(16), TransferState::Errored);
        assert_eq!(state_from_bits(2 | 4096), TransferState::QueuedRemotely);
    }
}
