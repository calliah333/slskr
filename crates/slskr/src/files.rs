//! Browsing and deleting below the downloads and incomplete directories
//! (`/api/files/{root}`).

use std::{
    fs, io,
    path::{Component, Path as FsPath, PathBuf},
};

use axum::{extract::State, http::StatusCode};
use jiff::Timestamp;
use serde::Deserialize;
use slskr_types::{
    config::Config,
    files::{FilesystemDirectory, FilesystemFile},
};

use crate::{
    app::AppState,
    auth::{Authenticated, RequireReadWrite},
    http::{ApiError, ApiResult, Json, Path, Query, Routes, blocking},
};

#[derive(Deserialize)]
struct ListQuery {
    /// Relative to the root, `/`-separated; the root itself when absent.
    #[serde(default)]
    path: String,
    #[serde(default)]
    recursive: bool,
}

#[derive(Deserialize)]
struct DeleteQuery {
    path: String,
}

pub fn routes() -> Routes {
    Routes::new()
        .get("/api/files/{root}", list)
        .delete("/api/files/{root}", remove)
}

/// `downloads` (`downloads.directory`) or `incomplete` (`downloads.incomplete_directory`).
fn root_path(options: &Config, root: &str) -> ApiResult<PathBuf> {
    match root {
        "downloads" => Ok(PathBuf::from(&options.downloads.directory)),
        "incomplete" => Ok(PathBuf::from(&options.downloads.incomplete_directory)),
        _ => Err(ApiError::NotFound(format!(
            "Unknown root '{root}'; expected downloads or incomplete"
        ))),
    }
}

async fn list(
    _auth: Authenticated,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<FilesystemDirectory>> {
    let root = root_path(&state.options.get(), &root)?;
    let relative = relative_path(&query.path)?;
    let listing = blocking(move || {
        let path = confined(&root, &relative, true)?;
        directory(&path, &relative, query.recursive)
    })
    .await?;
    Ok(Json(listing))
}

/// Deletes a file, or a directory with everything in it (204).
async fn remove(
    _auth: RequireReadWrite,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Query(query): Query<DeleteQuery>,
) -> ApiResult<StatusCode> {
    let root = root_path(&state.options.get(), &root)?;
    let relative = relative_path(&query.path)?;
    if relative.as_os_str().is_empty() {
        return Err(ApiError::forbidden(
            "Operation on the root directory is not permitted",
        ));
    }
    blocking(move || {
        let path = confined(&root, &relative, false)?;
        let metadata = fs::symlink_metadata(&path).map_err(map_io)?;
        if metadata.is_file() {
            fs::remove_file(path).map_err(map_io)
        } else if metadata.is_dir() {
            fs::remove_dir_all(path).map_err(map_io)
        } else {
            Err(ApiError::bad_request(
                "Path is neither a file nor a directory",
            ))
        }
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn relative_path(path: &str) -> ApiResult<PathBuf> {
    let normalized = path.replace('\\', "/");
    let normalized = normalized.trim_matches('/');
    let path = FsPath::new(normalized);
    if path
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(ApiError::bad_request(
            "path must be relative, without . or .. components",
        ));
    }
    Ok(path.to_path_buf())
}

fn confined(root: &FsPath, relative: &FsPath, allow_root: bool) -> ApiResult<PathBuf> {
    let canonical_root = root.canonicalize().map_err(map_io)?;
    let canonical = canonical_root
        .join(relative)
        .canonicalize()
        .map_err(map_io)?;
    if !canonical.starts_with(&canonical_root) || (!allow_root && canonical == canonical_root) {
        return Err(ApiError::forbidden("Path escapes the configured directory"));
    }
    Ok(canonical)
}

fn map_io(error: io::Error) -> ApiError {
    match error.kind() {
        io::ErrorKind::NotFound => ApiError::not_found(),
        io::ErrorKind::PermissionDenied => ApiError::forbidden("Access denied"),
        _ => ApiError::Internal(error.into()),
    }
}

fn display(path: &FsPath) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn directory(path: &FsPath, relative: &FsPath, recursive: bool) -> ApiResult<FilesystemDirectory> {
    let metadata = fs::metadata(path).map_err(map_io)?;
    if !metadata.is_dir() {
        return Err(ApiError::NotFound("Not a directory".into()));
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut listing = empty_directory(name.into_owned(), relative, &metadata);
    for entry in fs::read_dir(path).map_err(map_io)? {
        let entry = entry.map_err(map_io)?;
        let file_type = entry.file_type().map_err(map_io)?;
        if file_type.is_symlink() {
            continue;
        }
        // A lossy name or a literal separator could address a different entry on DELETE.
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.contains('\\') {
            continue;
        }
        let child_relative = relative.join(&name);
        let metadata = entry.metadata().map_err(map_io)?;
        if file_type.is_dir() {
            listing.directories.push(if recursive {
                directory(&entry.path(), &child_relative, true)?
            } else {
                empty_directory(name, &child_relative, &metadata)
            });
        } else if file_type.is_file() {
            listing.files.push(FilesystemFile {
                name,
                path: display(&child_relative),
                size: metadata.len(),
                created_at: date(metadata.created()),
                modified_at: date(metadata.modified()),
            });
        }
    }
    Ok(listing)
}

fn empty_directory(
    name: String,
    relative: &FsPath,
    metadata: &fs::Metadata,
) -> FilesystemDirectory {
    FilesystemDirectory {
        name,
        path: display(relative),
        created_at: date(metadata.created()),
        modified_at: date(metadata.modified()),
        files: Vec::new(),
        directories: Vec::new(),
    }
}

fn date(value: io::Result<std::time::SystemTime>) -> Timestamp {
    value
        .ok()
        .and_then(|time| Timestamp::try_from(time).ok())
        .unwrap_or_else(Timestamp::now)
}

#[cfg(all(test, unix))]
#[test]
fn listed_paths_identify_the_original_entry() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("a")).unwrap();
    fs::write(root.join("a/b"), []).unwrap();
    fs::write(root.join(r"a\b"), []).unwrap();
    fs::write(root.join(OsStr::from_bytes(b"\xff")), []).unwrap();
    fs::write(root.join("\u{fffd}"), []).unwrap();

    let listing = directory(root, FsPath::new(""), true).unwrap();
    assert_eq!(listing.files.len(), 1);
    assert_eq!(listing.files[0].path, "\u{fffd}");
    assert_eq!(listing.directories[0].files[0].path, "a/b");
}
