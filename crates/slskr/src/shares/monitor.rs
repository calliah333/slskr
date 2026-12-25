//! Rescan shares soon after their files change, instead of only on `shares.rescan_interval`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use notify::{Config, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher as _};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

use super::ShareService;

/// How long the shares must stay unchanged before a rescan, so a copied album
/// is scanned once, after its last file.
const QUIET: Duration = Duration::from_secs(5);
/// The longest a rescan waits for the shares to stop changing.
const MAX_DELAY: Duration = Duration::from_mins(1);

/// Changes that can alter a scan: files created, removed, renamed, retimed, or
/// closed after writing. Reads, such as uploads, are not reported at all.
const CHANGES: EventKindMask = EventKindMask::CREATE
    .union(EventKindMask::REMOVE)
    .union(EventKindMask::MODIFY_NAME)
    .union(EventKindMask::MODIFY_META)
    .union(EventKindMask::ACCESS_CLOSE);

impl ShareService {
    /// While `shares.rescan_interval` is set, watches the roots of the served
    /// shares and rescans after they change, until shutdown. Without a watch
    /// (no inotify, or too many directories), shares are rescanned only on
    /// that interval or on request.
    pub(super) async fn watch(self) {
        let shutdown = self.0.core.shutdown.clone();
        let paths = &self.0.core.paths;
        // The daemon's own writes, should a share contain them.
        let ignored: Arc<[PathBuf]> = [&paths.db_dir, &paths.logs_dir]
            .into_iter()
            .map(|dir| dir.canonicalize().unwrap_or_else(|_| dir.clone()))
            .collect();
        let changed = Arc::new(Notify::new());
        let mut scanned = self.0.changed.subscribe();
        let mut options = self.0.core.options.subscribe();
        let mut watching: Option<(Vec<Root>, RecommendedWatcher)> = None;
        loop {
            let roots = self.watched_roots();
            let roots = tokio::task::spawn_blocking(|| roots.into_iter().map(Root::new).collect())
                .await
                .unwrap_or_else(|_| Vec::new());
            if watching
                .as_ref()
                .is_none_or(|(current, _)| *current != roots)
            {
                watching = None;
                if !roots.is_empty() {
                    let missed = &changed;
                    let (changed, ignored, task_roots) =
                        (changed.clone(), ignored.clone(), roots.clone());
                    match tokio::task::spawn_blocking(move || {
                        watch(
                            task_roots.iter().map(|root| root.path.as_path()),
                            ignored,
                            changed,
                        )
                    })
                    .await
                    {
                        Ok(Ok(watcher)) => {
                            watching = Some((roots, watcher));
                            // The last scan may have missed what changed before.
                            missed.notify_one();
                        }
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "not watching shares for changes");
                        }
                        Err(error) => tracing::warn!(%error, "not watching shares for changes"),
                    }
                }
            }
            tokio::select! {
                () = shutdown.cancelled() => break,
                update = scanned.changed() => {
                    if update.is_err() {
                        break;
                    }
                }
                update = options.changed() => {
                    if update.is_err() {
                        break;
                    }
                }
                () = changed.notified() => {
                    if !settle(&changed, &shutdown).await {
                        break;
                    }
                    if self.0.core.options.get().shares.rescan_interval.is_none() {
                        continue;
                    }
                    if self.launch_scan().is_none() {
                        // The running scan may have missed this change.
                        changed.notify_one();
                    }
                }
            }
        }
    }

    /// The served shares' roots, leaving out those inside another; none while
    /// automatic rescans are off.
    fn watched_roots(&self) -> Vec<PathBuf> {
        if self.0.core.options.get().shares.rescan_interval.is_none() {
            return Vec::new();
        }
        let Some(snapshot) = self.snapshot() else {
            return Vec::new();
        };
        let roots: Vec<&Path> = snapshot
            .shares
            .values()
            .map(|share| share.root.as_path())
            .collect();
        let mut outer: Vec<PathBuf> = roots
            .iter()
            .filter(|root| {
                !roots
                    .iter()
                    .any(|other| other != *root && root.starts_with(other))
            })
            .map(|root| root.to_path_buf())
            .collect();
        outer.sort();
        outer
    }
}

/// A watched directory. A watch follows the directory itself, so one replaced at the same
/// path needs a new watch.
#[derive(Clone, PartialEq)]
struct Root {
    path: PathBuf,
    /// Device and inode number.
    identity: Option<(u64, u64)>,
}

impl Root {
    fn new(path: PathBuf) -> Self {
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            path.metadata().ok().map(|m| (m.dev(), m.ino()))
        };
        #[cfg(not(unix))]
        let identity = None;
        Self { path, identity }
    }
}

/// Waits until no change arrives for [`QUIET`], or [`MAX_DELAY`] has passed;
/// false on shutdown.
async fn settle(changed: &Notify, shutdown: &CancellationToken) -> bool {
    let deadline = Instant::now() + MAX_DELAY;
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return false,
            () = tokio::time::sleep_until((Instant::now() + QUIET).min(deadline)) => return true,
            () = changed.notified() => {}
        }
    }
}

/// Watches `roots` recursively without following symlinks, waking `changed`
/// on every change outside the `ignored` directories.
fn watch<'a>(
    roots: impl IntoIterator<Item = &'a Path>,
    ignored: Arc<[PathBuf]>,
    changed: Arc<Notify>,
) -> notify::Result<RecommendedWatcher> {
    let config = Config::default()
        .with_follow_symlinks(false)
        .with_event_kinds(CHANGES);
    let mut watcher = RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| {
            let relevant = event.as_ref().map_or(
                // A lost event, such as from a full kernel queue: rescan to be sure.
                true,
                |event| {
                    event.paths.is_empty()
                        || event
                            .paths
                            .iter()
                            .any(|path| !ignored.iter().any(|dir| path.starts_with(dir)))
                },
            );
            if relevant {
                changed.notify_one();
            }
        },
        config,
    )?;
    for root in roots {
        watcher.watch(root, RecursiveMode::Recursive)?;
    }
    Ok(watcher)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_replaced_root_is_another_root() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("music");
        fs::create_dir(&path).unwrap();
        let old = Root::new(path.clone());
        assert!(old == Root::new(path.clone()));
        fs::rename(&path, temp.path().join("music.old")).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(old != Root::new(path));
    }

    #[tokio::test]
    async fn changes_wake_the_watch_but_reads_and_ignored_writes_do_not() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let ignored = root.join("db");
        fs::create_dir(&ignored).unwrap();
        fs::write(root.join("track.flac"), b"audio").unwrap();
        let changed = Arc::new(Notify::new());
        let _watcher = watch(
            [root.as_path()],
            Arc::from([ignored.clone()]),
            changed.clone(),
        )
        .unwrap();
        let woken = || tokio::time::timeout(Duration::from_millis(500), changed.notified());

        fs::read(root.join("track.flac")).unwrap();
        fs::write(ignored.join("shares-cache.json"), b"{}").unwrap();
        assert!(woken().await.is_err(), "reads and ignored writes");

        fs::create_dir(root.join("album")).unwrap();
        assert!(woken().await.is_ok(), "a new directory");
        // Wait out the directory's own events before testing inside it.
        while woken().await.is_ok() {}
        fs::write(root.join("album/new.flac"), b"audio").unwrap();
        assert!(woken().await.is_ok(), "a file in a new directory");
        while woken().await.is_ok() {}
        fs::rename(root.join("track.flac"), root.join("album/track.flac")).unwrap();
        assert!(woken().await.is_ok(), "a move");
    }
}
