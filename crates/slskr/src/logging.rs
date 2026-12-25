//! Process logging, bounded live buffer, and log-file HTTP endpoints.

use crate::sync::Locked as _;
use std::{
    cell::Cell,
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use axum::{extract::State, response::IntoResponse};
use jiff::{Timestamp, civil::Date, tz::Offset};
use slskr_types::{
    config::Config,
    logs::{LogFile, LogRecord},
    realtime::{Event as LiveEvent, Topic},
};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{EnvFilter, Layer, fmt::MakeWriter, layer::Context, prelude::*};

use crate::{
    app::{AppState, Paths},
    auth::RequireAdmin,
    http::{ApiError, ApiResult, Json, Path, Routes},
    realtime::EventBus,
};

const LOG_BUFFER_CAPACITY: usize = 1000;

thread_local! {
    // Set while a record is buffered and published, with the buffer locked. A record
    // logged on this thread meanwhile is dropped instead of deadlocking.
    static BUFFERING: Cell<bool> = const { Cell::new(false) };
}

/// The recent log records, published as `log` events while the `logs` topic has
/// subscribers. Cheap to clone.
#[derive(Clone)]
pub struct LogBuffer(Arc<Inner>);

struct Inner {
    records: Mutex<VecDeque<LogRecord>>,
    bus: EventBus,
}

impl LogBuffer {
    pub fn new(bus: EventBus) -> Self {
        Self(Arc::new(Inner {
            records: Mutex::new(VecDeque::with_capacity(LOG_BUFFER_CAPACITY)),
            bus,
        }))
    }

    /// The buffered records and the last bus sequence number they include. Records are
    /// published while the buffer is locked, so the two are exact.
    pub fn snapshot_with_seq(&self) -> (u64, Vec<LogRecord>) {
        let records = self.0.records.locked();
        (self.0.bus.seq(), records.iter().cloned().collect())
    }

    fn push_line(&self, record: LogRecord) {
        BUFFERING.with(|buffering| {
            if buffering.replace(true) {
                return;
            }
            {
                let mut records = self.0.records.locked();
                if records.len() == LOG_BUFFER_CAPACITY {
                    records.pop_front();
                }
                self.0
                    .bus
                    .publish_with(Topic::Logs, || LiveEvent::Log(record.clone()));
                records.push_back(record);
            }
            buffering.set(false);
        });
    }
}

struct BufferLayer(LogBuffer);

#[derive(Default)]
struct EventMessage {
    message: String,
    fields: String,
}

impl Visit for EventMessage {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.record_debug(field, &value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(self.fields, "{}={value:?}", field.name());
        }
    }
}

impl<S: Subscriber> Layer<S> for BufferLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let mut visitor = EventMessage::default();
        event.record(&mut visitor);
        let message = if visitor.message.is_empty() {
            visitor.fields
        } else {
            if !visitor.fields.is_empty() {
                visitor.message.push(' ');
                visitor.message.push_str(&visitor.fields);
            }
            visitor.message
        };
        self.0.push_line(LogRecord {
            timestamp: Timestamp::now(),
            context: Some(metadata.target().to_owned()),
            sub_context: None,
            level: Some(metadata.level().as_str().to_ascii_lowercase()),
            message: Some(message),
        });
    }
}

/// Appends to `slskr-YYYYMMDD.log`, moving to a new file when the UTC date changes, so
/// each file holds one day and `retention.logs` can delete old days of a long run.
struct FileWriter {
    dir: PathBuf,
    current: Mutex<DayFile>,
}

struct DayFile {
    day: Date,
    file: File,
}

struct LockedFile<'a>(MutexGuard<'a, DayFile>);

impl FileWriter {
    fn open(dir: PathBuf) -> io::Result<Self> {
        let day = utc_today();
        let file = open_day(&dir, day)?;
        Ok(Self {
            dir,
            current: Mutex::new(DayFile { day, file }),
        })
    }
}

/// The current UTC date.
fn utc_today() -> Date {
    Offset::UTC.to_datetime(Timestamp::now()).date()
}

fn day_file(day: Date) -> String {
    format!("slskr-{}.log", day.strftime("%Y%m%d"))
}

fn open_day(dir: &std::path::Path, day: Date) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(day_file(day)))
}

impl<'a> MakeWriter<'a> for FileWriter {
    type Writer = LockedFile<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        let mut current = self.current.locked();
        let today = utc_today();
        if current.day != today {
            // Keep writing to the old file if the new one cannot be opened.
            if let Ok(file) = open_day(&self.dir, today) {
                *current = DayFile { day: today, file };
            }
        }
        LockedFile(current)
    }
}

impl Write for LockedFile<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.file.flush()
    }
}

/// Initializes tracing and returns the shared live log buffer.
pub fn init(options: &Config, paths: &Paths, bus: EventBus) -> anyhow::Result<LogBuffer> {
    let buffer = LogBuffer::new(bus);
    let file = if options.logging.file {
        std::fs::create_dir_all(&paths.logs_dir)?;
        Some(
            tracing_subscriber::fmt::layer()
                .with_writer(FileWriter::open(paths.logs_dir.clone())?)
                .with_ansi(false),
        )
    } else {
        None
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(format!("{},lofty=error", options.logging.level.as_str()))
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(BufferLayer(buffer.clone()))
        .with(file)
        .try_init()?;
    Ok(buffer)
}

/// Applies `retention.logs` now and hourly: deletes `slskr-*.log` files not written to within
/// the configured age.
pub(crate) fn start_retention(core: &crate::app::Core) {
    let options = core.options.clone();
    let dir = core.paths.logs_dir.clone();
    let shutdown = core.shutdown.clone();
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_hours(1));
        while shutdown.run_until_cancelled(timer.tick()).await.is_some() {
            let Some(age) = options.get().retention.logs else {
                continue;
            };
            let dir = dir.clone();
            let _ = tokio::task::spawn_blocking(move || prune_files(&dir, age)).await;
        }
    });
}

fn prune_files(dir: &std::path::Path, max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let today = day_file(utc_today());
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // Today's file is still open: later lines would go to a deleted file.
        if !(name.starts_with("slskr-") && name.ends_with(".log")) || name == today {
            continue;
        }
        let expired = entry.metadata().is_ok_and(|metadata| {
            metadata.is_file()
                && metadata
                    .modified()
                    .ok()
                    .and_then(|modified| now.duration_since(modified).ok())
                    .is_some_and(|age| age > max_age)
        });
        if expired && let Err(error) = std::fs::remove_file(entry.path()) {
            tracing::warn!(%error, file = name, "could not delete expired log file");
        }
    }
}

pub fn routes() -> Routes {
    Routes::new()
        .get("/api/logs", live)
        .get("/api/logs/files", list_files)
        .get("/api/logs/files/{name}", get_file)
}

async fn live(_admin: RequireAdmin, State(state): State<AppState>) -> Json<Vec<LogRecord>> {
    Json(state.core.logs.snapshot_with_seq().1)
}

async fn list_files(
    _admin: RequireAdmin,
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<LogFile>>> {
    let dir = &state.core.paths.logs_dir;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Json(Vec::new()));
        }
        Err(e) => return Err(ApiError::Internal(e.into())),
    };
    let mut files = Vec::new();
    for entry in entries {
        // Like upstream's IgnoreInaccessible, skip entries that cannot be inspected.
        let Ok(entry) = entry else { continue };
        let Ok(ty) = entry.file_type() else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        // Upstream skips hidden and reparse-point (symlink) entries.
        if !ty.is_file()
            || ty.is_symlink()
            || name.starts_with('.')
            || !name.to_ascii_lowercase().ends_with(".log")
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        files.push(LogFile {
            name,
            size: metadata.len(),
            created_at: file_date(metadata.created()),
            modified_at: file_date(metadata.modified()),
        });
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(files))
}

fn file_date(value: io::Result<std::time::SystemTime>) -> Timestamp {
    value
        .ok()
        .and_then(|time| Timestamp::try_from(time).ok())
        .unwrap_or_else(Timestamp::now)
}

async fn get_file(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(filename): Path<String>,
) -> ApiResult<axum::response::Response> {
    let file = safe_log_path(&state.core.paths.logs_dir, &filename)?;
    let data = tokio::fs::read(file).await.map_err(io_error)?;
    let content_type = (
        axum::http::header::CONTENT_TYPE,
        "text/plain; charset=utf-8",
    );
    Ok(([content_type], String::from_utf8_lossy_owned(data)).into_response())
}

/// 404 for a missing file, 500 otherwise.
fn io_error(error: io::Error) -> ApiError {
    if error.kind() == io::ErrorKind::NotFound {
        ApiError::not_found()
    } else {
        ApiError::Internal(error.into())
    }
}

fn safe_log_path(root: &std::path::Path, filename: &str) -> ApiResult<PathBuf> {
    if filename.trim().is_empty()
        || filename.contains('/')
        || filename.contains('\\')
        || filename == "."
        || filename == ".."
    {
        return Err(ApiError::bad_request("Filename must be a single filename"));
    }
    if !filename.to_ascii_lowercase().ends_with(".log") {
        return Err(ApiError::forbidden("Only .log files may be retrieved"));
    }
    let root = root.canonicalize().map_err(io_error)?;
    let path = root.join(filename);
    let meta = std::fs::symlink_metadata(&path).map_err(io_error)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ApiError::forbidden("Log path is not a regular file"));
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| ApiError::Internal(e.into()))?;
    if canonical.parent() != Some(root.as_path()) {
        return Err(ApiError::forbidden("Log path escapes log directory"));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_name_their_level_like_the_configuration() {
        use tracing_subscriber::prelude::*;
        let buffer = LogBuffer::new(EventBus::new());
        let subscriber = tracing_subscriber::registry().with(BufferLayer(buffer.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!("x");
            tracing::warn!("x");
        });
        let (_, records) = buffer.snapshot_with_seq();
        let levels: Vec<_> = records.iter().filter_map(|r| r.level.as_deref()).collect();
        assert_eq!(levels, ["trace", "warn"]);
    }

    #[test]
    fn file_writer_moves_to_a_new_file_when_the_day_changes() {
        let dir = tempfile::tempdir().unwrap();
        let writer = FileWriter::open(dir.path().to_path_buf()).unwrap();
        let yesterday = utc_today().yesterday().unwrap();
        writer.current.locked().day = yesterday;
        writer.make_writer().write_all(b"today\n").unwrap();
        let today = dir.path().join(day_file(utc_today()));
        assert_eq!(std::fs::read_to_string(today).unwrap(), "today\n");
        assert_eq!(writer.current.locked().day, utc_today());
    }

    #[test]
    fn retention_keeps_the_file_being_written() {
        let dir = tempfile::tempdir().unwrap();
        let hour = std::time::Duration::from_hours(1);
        let day = utc_today();
        for day in [day, day.yesterday().unwrap()] {
            open_day(dir.path(), day)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - 2 * hour)
                .unwrap();
        }
        prune_files(dir.path(), hour);
        let left = std::fs::read_dir(dir.path()).unwrap();
        let left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(left, [day_file(day).as_str()]);
    }
}
