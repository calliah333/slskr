//! Parse share specifications and build an index without following symlinks.

use std::{
    cell::OnceCell,
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use jiff::Timestamp;
use regex::{RegexSet, RegexSetBuilder};
use sha1::{Digest, Sha1};
use tokio_util::sync::CancellationToken;
use walkdir::cursor::Cursor;

use crate::sync::Locked as _;

use super::{ScanOptions, ShareContents, ShareFile, Snapshot, audio, valid_remote_component};

#[derive(Debug)]
pub(super) struct ShareSpec<'a> {
    pub raw: &'a str,
    pub local: &'a Path,
    pub alias: &'a str,
    pub excluded: bool,
}

impl<'a> ShareSpec<'a> {
    pub(super) fn parse(raw: &'a str) -> Self {
        let raw = raw.trim_end_matches(['/', '\\']);
        let (excluded, body) = raw
            .strip_prefix(['-', '!'])
            .map_or((false, raw), |body| (true, body));
        let (alias, local) = body
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(']'))
            .unwrap_or_else(|| (body.rsplit(['/', '\\']).next().unwrap_or_default(), body));
        Self {
            raw,
            local: Path::new(local),
            alias,
            excluded,
        }
    }

    pub(super) fn id(&self) -> String {
        format!("{:X}", Sha1::digest(self.alias.as_bytes()))
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            valid_remote_component(self.alias) && !self.alias.trim().is_empty(),
            "invalid share alias in {:?}",
            self.raw
        );
        ensure!(
            self.local.is_absolute(),
            "share path is not absolute in {:?}",
            self.raw
        );
        ensure!(
            self.local.parent().is_some(),
            "cannot share a filesystem root: {:?}",
            self.raw
        );
        ensure!(
            self.local
                .components()
                .all(|part| !matches!(part, Component::CurDir | Component::ParentDir))
                && !self
                    .local
                    .as_os_str()
                    .to_string_lossy()
                    .split(std::path::is_separator)
                    .any(|part| part == "." || part == ".."),
            "unsafe share path in {:?}",
            self.raw
        );
        Ok(())
    }
}

pub(super) fn specs(roots: &[String]) -> impl Iterator<Item = ShareSpec<'_>> {
    let mut unique = HashSet::with_capacity(roots.len());
    roots
        .iter()
        .map(|spec| ShareSpec::parse(spec))
        .filter(move |spec| unique.insert(spec.raw))
}

pub(super) fn scan_roots(
    options: ScanOptions,
    previous: Option<&Snapshot>,
    cancel: &CancellationToken,
    progress: impl Fn(u32) + Sync,
) -> Result<Snapshot> {
    ensure!(!cancel.is_cancelled(), "share scan cancelled");
    let scanned_at = Timestamp::now();
    let filters = RegexSetBuilder::new(&options.filters)
        .case_insensitive(true)
        .build()
        .context("compiling share filters")?;
    let mut aliases = HashSet::new();
    let mut roots = HashSet::new();
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    for spec in specs(&options.directories) {
        ensure!(!cancel.is_cancelled(), "share scan cancelled");
        spec.validate()?;
        ensure!(
            aliases.insert(spec.alias),
            "duplicate share alias: {:?}",
            spec.alias
        );
        if spec.excluded {
            let local = match spec.local.canonicalize() {
                Ok(path) => path,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => spec.local.to_owned(),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("resolving excluded share {}", spec.local.display())
                    });
                }
            };
            excludes.push(local);
        } else {
            let metadata = fs::symlink_metadata(spec.local)
                .with_context(|| format!("opening share root {}", spec.local.display()))?;
            ensure!(
                metadata.is_dir(),
                "share root is not a real directory: {}",
                spec.local.display()
            );
            let root = spec
                .local
                .canonicalize()
                .with_context(|| format!("resolving share root {}", spec.local.display()))?;
            ensure!(
                roots.insert(root.clone()),
                "duplicate share directory: {}",
                root.display()
            );
            includes.push((spec, root));
        }
    }

    let previous = Previous::new(previous);
    let skip = Skip {
        roots: &roots,
        excludes: &excludes,
        filters: &filters,
    };
    let mut shares = BTreeMap::new();
    let mut pending = 0u32;
    let mut resolved = 0_u32;
    for (spec, root) in includes {
        ensure!(!cancel.is_cancelled(), "share scan cancelled");
        if excludes.iter().any(|path| root.starts_with(path)) {
            continue;
        }
        let walk = Walk {
            skip: &skip,
            previous: &previous,
            cancel,
        };
        let (contents, ready) = walk.root(&spec, root, |count| {
            progress(resolved.saturating_add(count));
        })?;
        resolved = resolved.saturating_add(ready);
        pending = pending.saturating_add(contents.file_count - ready);
        shares.insert(spec.alias.to_owned(), contents);
    }
    drop(previous); // Release the moved-file lookup before probing audio.
    progress(resolved);
    read_headers(&mut shares, pending, cancel, |done| {
        progress(resolved.saturating_add(done));
    })?;
    Ok(Snapshot {
        options,
        scanned_at,
        shares,
        index: Default::default(),
        browse: Default::default(),
    })
}

/// What a share walk leaves out.
struct Skip<'a> {
    /// Other share roots: each is walked on its own.
    roots: &'a HashSet<PathBuf>,
    /// Excluded share directories.
    excludes: &'a [PathBuf],
    /// `shares.exclude` patterns.
    filters: &'a RegexSet,
}

/// The last scan, whose audio properties are reused for unchanged files.
struct Previous<'a> {
    /// Its shares by local root, deepest first.
    shares: Vec<(&'a Path, &'a str, &'a ShareContents)>,
    /// Its probed files by name, size and modification time, built on the
    /// first audio file not found in place: a moved or renamed folder.
    moved: OnceCell<HashMap<(&'a str, u64, Timestamp), &'a ShareFile>>,
}

impl<'a> Previous<'a> {
    fn new(snapshot: Option<&'a Snapshot>) -> Self {
        let mut shares: Vec<_> = snapshot
            .into_iter()
            .flat_map(|snapshot| &snapshot.shares)
            .map(|(alias, contents)| (contents.root.as_path(), alias.as_str(), contents))
            .collect();
        shares.sort_by_key(|(root, ..)| std::cmp::Reverse(root.components().count()));
        Self {
            shares,
            moved: OnceCell::new(),
        }
    }

    /// The files the last scan found in the local directory `path`, whatever
    /// share alias or settings it was scanned under.
    fn directory(&self, path: &Path) -> Option<&'a [ShareFile]> {
        self.shares.iter().find_map(|&(root, alias, contents)| {
            let relative = path.strip_prefix(root).ok()?;
            let mut remote = String::from(alias);
            for part in relative.components() {
                remote.push('\\');
                remote.push_str(part.as_os_str().to_str()?);
            }
            contents.directories.get(&remote).map(Vec::as_slice)
        })
    }

    /// A probed file from the last scan with the same name, size and
    /// modification time: in place, or anywhere else after a move.
    fn file(
        &self,
        files: Option<&'a [ShareFile]>,
        name: &str,
        size: u64,
        modified: Option<Timestamp>,
    ) -> Option<&'a ShareFile> {
        let modified = modified?;
        files
            .and_then(|files| {
                let index = files
                    .binary_search_by(|file| file.name.as_str().cmp(name))
                    .ok()?;
                Some(&files[index])
            })
            .filter(|file| file.modified == Some(modified) && file.size == size && file.probed())
            .or_else(|| self.moved().get(&(name, size, modified)).copied())
    }

    fn moved(&self) -> &HashMap<(&'a str, u64, Timestamp), &'a ShareFile> {
        self.moved.get_or_init(|| {
            self.shares
                .iter()
                .flat_map(|(_, _, contents)| contents.directories.values().flatten())
                .filter(|file| file.probed())
                .filter_map(|file| Some(((file.name.as_str(), file.size, file.modified?), file)))
                .collect()
        })
    }
}

struct Walk<'a, 'snapshot> {
    skip: &'a Skip<'a>,
    previous: &'a Previous<'snapshot>,
    cancel: &'a CancellationToken,
}

impl Walk<'_, '_> {
    /// Lists one share root and counts files that need no header read.
    fn root(
        &self,
        spec: &ShareSpec<'_>,
        root: PathBuf,
        progress: impl Fn(u32),
    ) -> Result<(ShareContents, u32)> {
        let mut directories = BTreeMap::<String, Vec<ShareFile>>::new();
        let mut file_count = 0u32;
        let mut resolved = 0u32;
        let mut parents = Vec::<(String, Option<&[ShareFile]>)>::new();
        let mut entries = Cursor::builder()
            .follow_links(false)
            .follow_root_links(false)
            .build(&root);
        while let Some(entry) = entries.next() {
            ensure!(!self.cancel.is_cancelled(), "share scan cancelled");
            let current = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(%error, "skipping inaccessible share entry");
                    continue;
                }
            };
            let entry = current.dir_entry();
            let depth = entry.depth();
            let path = entry.path();
            let file_type = entry.file_type();
            let is_dir = file_type.is_dir();
            if !is_dir && !file_type.is_file() {
                continue;
            }
            let Some(name) = (if depth == 0 {
                Some(spec.alias)
            } else {
                entry.file_name().to_str()
            }) else {
                if is_dir {
                    entries.skip_current_dir();
                }
                continue;
            };
            let skip = self.skip;
            if depth > 0
                && (!valid_remote_component(name)
                    || name.starts_with('.')
                    || (is_dir && skip.roots.contains(path))
                    || skip
                        .excludes
                        .iter()
                        .any(|exclude| path.starts_with(exclude))
                    || is_filtered(path, &root, spec.local, skip.filters))
            {
                if is_dir {
                    entries.skip_current_dir();
                }
                continue;
            }
            if is_dir {
                parents.truncate(depth);
                let remote = parents.last().map_or_else(
                    || spec.alias.to_owned(),
                    |(parent, _)| format!("{parent}\\{name}"),
                );
                directories.insert(remote.clone(), Vec::new());
                parents.push((remote, self.previous.directory(path)));
                continue;
            }
            let Some((parent, cached)) = depth.checked_sub(1).and_then(|idx| parents.get(idx))
            else {
                continue;
            };
            // With no max_open limit, only the traversal root lacks a parent.
            let directory = current.parent().context("missing share directory handle")?;
            let metadata = match directory.symlink_metadata(entry.file_name()) {
                Ok(metadata) => metadata,
                Err(error) => {
                    tracing::warn!(%error, "skipping inaccessible shared file");
                    continue;
                }
            };
            if !metadata.is_file() {
                continue;
            }
            let extension = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map_or_else(String::new, str::to_lowercase);
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| Timestamp::try_from(time).ok());
            let size = metadata.len();
            let files = directories
                .get_mut(parent)
                .expect("scanned parent directory");
            let kind = audio::file_type(&extension);
            let reused = kind.and_then(|_| self.previous.file(*cached, name, size, modified));
            if kind.is_none() || reused.is_some() {
                resolved = resolved.saturating_add(1);
            }
            files.push(ShareFile {
                name: name.into(),
                modified,
                size,
                extension,
                attributes: reused.map_or_else(Vec::new, |file| file.attributes.clone()),
                unreadable: reused.is_some_and(|file| file.unreadable),
            });
            file_count = file_count.saturating_add(1);
            if file_count == 1 || file_count.is_multiple_of(128) {
                progress(resolved);
            }
        }
        for files in directories.values_mut() {
            files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        }
        Ok((
            ShareContents {
                root,
                configured_root: spec.local.to_owned(),
                directories,
                file_count,
            },
            resolved,
        ))
    }
}

/// Header reads in flight at once: a disk reorders queued reads to cut seeking,
/// and SSDs and network filesystems serve many at once.
const READERS: usize = 32;

/// Reads audio properties into the scanned files; `progress` gets the number of
/// reads done.
fn read_headers(
    shares: &mut BTreeMap<String, ShareContents>,
    pending: u32,
    cancel: &CancellationToken,
    progress: impl Fn(u32) + Sync,
) -> Result<()> {
    if pending == 0 {
        return Ok(());
    }
    // Hand each worker a distinct mutable file. Only paths for active reads
    // need storage, and results go directly into the snapshot.
    let roots: Vec<_> = shares
        .values()
        .map(|contents| Dir::open_ambient_dir(&contents.root, ambient_authority()).ok())
        .collect();
    let jobs = Mutex::new(shares.values_mut().zip(&roots).flat_map(|(share, root)| {
        share.directories.iter_mut().flat_map(move |(name, files)| {
            // The first component is the alias. All others were validated by the walk.
            let parent: PathBuf = name.split('\\').skip(1).collect();
            files.iter_mut().filter_map(move |file| {
                if file.probed() {
                    return None;
                }
                let kind = audio::file_type(&file.extension)?;
                Some((root, parent.join(&file.name), kind, file))
            })
        })
    }));
    let done = AtomicU32::new(0);
    let read = || {
        while !cancel.is_cancelled() {
            let Some((root, relative, kind, file)) = jobs.locked().next() else {
                break;
            };
            // A file that could not be opened is read again next scan.
            if let Some(attributes) = root
                .as_ref()
                .and_then(|dir| audio::read(dir, &relative, kind))
            {
                file.unreadable = attributes.is_empty();
                file.attributes = attributes;
            }
            let done = done.fetch_add(1, Ordering::Relaxed) + 1;
            if done.is_multiple_of(128) {
                progress(done);
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..READERS.min(pending as usize) {
            scope.spawn(read);
        }
        read();
    });
    ensure!(!cancel.is_cancelled(), "share scan cancelled");
    progress(pending);
    Ok(())
}

fn is_filtered(path: &Path, root: &Path, configured_root: &Path, filters: &RegexSet) -> bool {
    if filters.is_empty() {
        return false;
    }
    if configured_root == root {
        filters.is_match(&path.to_string_lossy())
    } else {
        let configured = configured_root.join(path.strip_prefix(root).expect("walked share path"));
        filters.is_match(&configured.to_string_lossy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shares::{Attribute, AttributeType, NamedAttribute};

    #[cfg(unix)]
    #[test]
    fn replacing_a_directory_during_the_walk_cannot_redirect_metadata_reads() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("share");
        let album = root.join("album");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&album).unwrap();
        fs::create_dir(&outside).unwrap();
        for name in ["a.txt", "b.txt"] {
            fs::write(album.join(name), b"one").unwrap();
            fs::write(outside.join(name), b"private").unwrap();
        }
        let snapshot = scan_roots(
            ScanOptions::shared(vec![format!("[music]{}", root.display())]),
            None,
            &CancellationToken::new(),
            |count| {
                if count == 1 && !album.is_symlink() {
                    fs::rename(&album, temp.path().join("moved")).unwrap();
                    std::os::unix::fs::symlink(&outside, &album).unwrap();
                }
            },
        )
        .unwrap();
        assert!(album.is_symlink());
        let files = snapshot.files("music\\album");
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|file| file.size == 3));
    }

    #[test]
    fn header_workers_use_the_correct_root_and_relative_directory() {
        let temp = tempfile::tempdir().unwrap();
        let mut specs = Vec::new();
        for alias in ["z", "a"] {
            let root = temp.path().join(alias);
            fs::create_dir_all(root.join("album/disc")).unwrap();
            specs.push(format!("[{alias}]{}", root.display()));
            for path in ["track.wav", "album/disc/track.wav"] {
                if (alias == "a") == path.contains('/') {
                    fs::write(root.join(path), audio::wav()).unwrap();
                } else {
                    fs::write(root.join(path), b"broken").unwrap();
                }
            }
        }
        let snapshot = scan_roots(
            ScanOptions::shared(specs),
            None,
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        for directory in ["a", "z\\album\\disc"] {
            assert!(snapshot.files(directory)[0].unreadable);
        }
        for directory in ["z", "a\\album\\disc"] {
            assert_eq!(snapshot.files(directory)[0].attributes.len(), 3);
        }
    }

    #[test]
    fn rescans_reuse_audio_properties_until_files_change() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("album")).unwrap();
        for n in 0..40 {
            fs::write(root.join(format!("album/{n:02}.wav")), audio::wav()).unwrap();
        }
        fs::write(root.join("album/broken.wav"), b"invalid audio").unwrap();
        fs::write(root.join("album/cover.jpg"), b"image").unwrap();
        let scan = |alias: &str, previous: Option<&Snapshot>| {
            let seen = AtomicU32::new(0);
            let snapshot = scan_roots(
                ScanOptions::shared(vec![format!("[{alias}]{}", root.display())]),
                previous,
                &CancellationToken::new(),
                |count| seen.store(count, Ordering::Relaxed),
            )
            .unwrap();
            assert_eq!(seen.into_inner(), 42);
            snapshot
        };
        let file = |snapshot: &Snapshot, directory: &str, name: &str| {
            let files = snapshot.files(directory);
            let index = files.iter().position(|file| file.name == name).unwrap();
            (files[index].attributes.clone(), files[index].unreadable)
        };

        // Every header is read once, across the reader threads.
        let mut first = scan("music", None);
        assert!(
            first.files("music\\album")[..40]
                .iter()
                .all(|file| file.attributes.len() == 3 && !file.unreadable)
        );
        assert_eq!(
            file(&first, "music\\album", "broken.wav"),
            (Vec::new(), true)
        );
        assert_eq!(
            file(&first, "music\\album", "cover.jpg"),
            (Vec::new(), false)
        );

        // A later scan keeps them under a new alias and after a move.
        let marked = Attribute {
            kind: AttributeType::Named(NamedAttribute::BitRate),
            value: 320,
        };
        first
            .shares
            .get_mut("music")
            .unwrap()
            .directories
            .get_mut("music\\album")
            .unwrap()[0]
            .attributes = vec![marked.clone()];
        let renamed = scan("renamed", Some(&first));
        assert_eq!(
            file(&renamed, "renamed\\album", "00.wav"),
            (vec![marked.clone()], false)
        );
        assert_eq!(
            file(&renamed, "renamed\\album", "broken.wav"),
            (Vec::new(), true)
        );
        fs::rename(root.join("album"), root.join("moved")).unwrap();
        let moved = scan("renamed", Some(&renamed));
        assert_eq!(
            file(&moved, "renamed\\moved", "00.wav"),
            (vec![marked], false)
        );
        assert_eq!(
            file(&moved, "renamed\\moved", "broken.wav"),
            (Vec::new(), true)
        );

        // Changed files are read again.
        let mut longer = audio::wav();
        longer.extend([0; 2]);
        fs::write(root.join("moved/00.wav"), longer).unwrap();
        fs::write(root.join("moved/broken.wav"), audio::wav()).unwrap();
        let changed = scan("renamed", Some(&moved));
        for name in ["00.wav", "broken.wav"] {
            let (attributes, unreadable) = file(&changed, "renamed\\moved", name);
            assert!(attributes.len() == 3 && attributes[0].value != 320 && !unreadable);
        }
    }

    #[test]
    fn upstream_share_id_and_spec_syntax() {
        let share = ShareSpec::parse("[abc]/some/music/");
        assert_eq!(share.id(), "A9993E364706816ABA3E25717850C26C9CD0D89D");
        assert_eq!(share.raw, "[abc]/some/music");
        assert_eq!(share.local, Path::new("/some/music"));
        assert!(!share.excluded);
        assert_eq!(ShareSpec::parse("-/some/music").alias, "music");
        assert!(ShareSpec::parse("!/some/music").excluded);
        assert!(ShareSpec::parse("[a\\b]/some/music").validate().is_err());
        assert!(ShareSpec::parse("[a]relative/music").validate().is_err());
        assert!(ShareSpec::parse("[a]/some/./music").validate().is_err());
    }

    #[test]
    fn deepest_root_wins_and_exclusions_and_regex_prune_subtrees() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for dir in ["nested", "private", "Filtered", "empty"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        for path in [
            "a.MP3",
            "nested/song.flac",
            "private/secret.mp3",
            "Filtered/secret.mp3",
            "ignore.TMP",
        ] {
            fs::write(root.join(path), b"audio").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("private"), root.join("linked")).unwrap();
        let snapshot = scan_roots(
            ScanOptions {
                directories: vec![
                    format!("[collection]{}", root.display()),
                    format!("[album]{}", root.join("nested").display()),
                    format!("!{}", root.join("private").display()),
                ],
                filters: vec![r"\.tmp$".into(), r"Filtered$".into()],
            },
            None,
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        let collection = &snapshot.shares["collection"];
        assert_eq!(
            collection
                .directories
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["collection", "collection\\empty"]
        );
        assert_eq!(collection.directories["collection"][0].extension, "mp3");
        assert_eq!(
            snapshot.shares["album"].directories["album"][0].name,
            "song.flac"
        );
        assert_eq!(super::super::snapshot_counts(&snapshot), (3, 2));
    }

    #[test]
    fn cancelled_scan_does_not_build_an_index() {
        let token = CancellationToken::new();
        token.cancel();
        assert!(scan_roots(ScanOptions::shared(Vec::new()), None, &token, |_| {}).is_err());
    }
}
