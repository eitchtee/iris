//! File transfer over HTTP next to the session, anywhere on this system or in one folder.

use std::{
    ffi::OsStr,
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};

use axum::{
    body::Body,
    extract::{Extension, Query, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
};
use tokio_util::io::ReaderStream;

use crate::{server::Host, SessionPermissions};

/// Of the session that a request belongs to.
type Permissions = watch::Receiver<SessionPermissions>;

pub(crate) fn routes(host: Arc<Host>) -> Router<Arc<Host>> {
    Router::new()
        .route("/files/list", get(list))
        .route("/files/download", get(download))
        .route("/files/upload", put(upload))
        .route_layer(middleware::from_fn_with_state(host, require_session))
}

async fn require_session(
    State(host): State<Arc<Host>>,
    mut request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
    let Some(permissions) = token.and_then(|t| host.permissions(t)) else {
        return FileError(StatusCode::UNAUTHORIZED, "no such session").into_response();
    };
    if !permissions.borrow().files {
        return TURNED_OFF.into_response();
    }
    request.extensions_mut().insert(permissions);
    next.run(request).await
}

struct FileError(StatusCode, &'static str);

/// What clients can list, download and upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileAccess {
    /// Whatever the host's own user can reach, named by absolute paths.
    FullSystem,
    /// Only this folder, created if missing. Paths are relative to it and separated by `/`.
    Jailed(PathBuf),
}

impl FileAccess {
    /// What a client's path names. It may not exist, and symlinks take [`Self::resolve`].
    fn locate(&self, path: &str) -> Result<PathBuf, FileError> {
        match self {
            Self::FullSystem => absolute(path),
            Self::Jailed(root) => join(root, path),
        }
    }

    async fn resolve(&self, path: PathBuf) -> Result<PathBuf, FileError> {
        match self {
            Self::FullSystem => Ok(path),
            Self::Jailed(root) => inside(root, &path).await,
        }
    }

    /// How a client names `path`. The shared folder itself is `.`, because an empty path stands
    /// for the list of drives.
    fn shown(&self, path: &Path) -> String {
        let Self::Jailed(root) = self else {
            return path.display().to_string();
        };
        let parts = path.strip_prefix(root).unwrap_or(path).components();
        let parts: Vec<_> = parts.map(|p| p.as_os_str().to_string_lossy()).collect();
        if parts.is_empty() {
            ".".into()
        } else {
            parts.join("/")
        }
    }

    /// Where "up" leads from a folder.
    fn parent(&self, path: &Path) -> Option<String> {
        match self {
            Self::Jailed(root) if path == root => None,
            _ => match path.parent() {
                Some(parent) => Some(self.shown(parent)),
                // From a drive to the list of drives.
                None => cfg!(windows).then(String::new),
            },
        }
    }
}

const OUTSIDE: FileError = FileError(StatusCode::FORBIDDEN, "outside the shared folder");
const TURNED_OFF: FileError = FileError(StatusCode::FORBIDDEN, "file transfer is turned off");

impl IntoResponse for FileError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

impl From<io::Error> for FileError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
                Self(StatusCode::NOT_FOUND, "not found")
            }
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                Self(StatusCode::FORBIDDEN, "access denied")
            }
            io::ErrorKind::AlreadyExists => Self(StatusCode::CONFLICT, "already exists"),
            io::ErrorKind::StorageFull => Self(StatusCode::INSUFFICIENT_STORAGE, "disk full"),
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidFilename => {
                Self(StatusCode::BAD_REQUEST, "invalid path")
            }
            _ => {
                log::warn!("file transfer: {e}");
                Self(StatusCode::INTERNAL_SERVER_ERROR, "file system error")
            }
        }
    }
}

#[derive(Deserialize)]
struct Target {
    /// See [`FileAccess`].
    #[serde(default)]
    path: String,
}

/// On Windows a colon in a name opens an alternate data stream.
fn names_a_stream(name: &OsStr) -> bool {
    cfg!(windows) && name.to_string_lossy().contains(':')
}

fn absolute(path: &str) -> Result<PathBuf, FileError> {
    let path = Path::new(path);
    let plain = path.components().all(|part| match part {
        Component::ParentDir => false,
        Component::Normal(name) => !names_a_stream(name),
        _ => true,
    });
    if path.is_absolute() && plain {
        // Leaves out doubled and trailing separators.
        Ok(path.components().collect())
    } else {
        Err(FileError(StatusCode::BAD_REQUEST, "invalid path"))
    }
}

/// Joins a client's path to `root`, refusing any that could name something elsewhere.
/// Symlinks are not checked yet; that takes [`inside`].
fn join(root: &Path, path: &str) -> Result<PathBuf, FileError> {
    let mut joined = root.to_path_buf();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(p) if !names_a_stream(p) => joined.push(p),
            Component::CurDir => {}
            _ => return Err(OUTSIDE),
        }
    }
    Ok(joined)
}

/// Resolves symlinks in an existing path, which must still be under `root`.
async fn inside(root: &Path, path: &Path) -> Result<PathBuf, FileError> {
    let real = tokio::fs::canonicalize(path).await?;
    if real.starts_with(root) {
        Ok(real)
    } else {
        Err(OUTSIDE)
    }
}

#[derive(Serialize)]
struct Entry {
    name: String,
    path: String,
    is_dir: bool,
    size: u64,
    modified_unix: u64,
}

#[derive(Debug, Serialize)]
struct Shortcut {
    label: &'static str,
    path: String,
}

#[derive(Serialize)]
struct Listing {
    current_path: String,
    parent_path: Option<String>,
    shortcuts: Vec<Shortcut>,
    entries: Vec<Entry>,
}

/// The usual places that exist here.
fn shortcuts() -> Vec<Shortcut> {
    let drives = if cfg!(windows) {
        ""
    } else if cfg!(target_os = "macos") {
        "/Volumes"
    } else {
        "/"
    };
    let mut found = vec![Shortcut {
        label: "Drives",
        path: drives.into(),
    }];
    // The Windows service runs as LocalSystem, whose own folders are of no use to anyone.
    let home = dirs::home_dir().filter(|home| !home.ends_with("systemprofile"));
    if home.is_some() {
        let personal = [
            ("Home", home),
            ("Desktop", dirs::desktop_dir()),
            ("Downloads", dirs::download_dir()),
            ("Documents", dirs::document_dir()),
        ];
        found.extend(personal.into_iter().filter_map(|(label, path)| {
            let path = path.filter(|path| path.is_dir())?;
            let path = path.display().to_string();
            Some(Shortcut { label, path })
        }));
    }
    found
}

#[cfg(windows)]
fn drives() -> Vec<Entry> {
    use windows::{
        core::HSTRING,
        Win32::{
            Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW},
            System::{
                Diagnostics::Debug::{
                    SetThreadErrorMode, SEM_FAILCRITICALERRORS, THREAD_ERROR_MODE,
                },
                WindowsProgramming::{DRIVE_CDROM, DRIVE_REMOTE, DRIVE_REMOVABLE},
            },
        },
    };

    // Otherwise Windows may ask on the screen for a disk to be inserted.
    let mut mode = THREAD_ERROR_MODE::default();
    // SAFETY: `mode` outlives the call.
    let quiet = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, Some(&mut mode)) };
    // SAFETY: no preconditions.
    let mounted = unsafe { GetLogicalDrives() };
    let drives = ('A'..='Z').enumerate().filter_map(|(bit, letter)| {
        if mounted & (1 << bit) == 0 {
            return None;
        }
        let path = format!("{letter}:\\");
        let root = HSTRING::from(&path);
        // SAFETY: `root` is a null-terminated string that outlives the call.
        let kind = unsafe { GetDriveTypeW(&root) };
        let mut label = [0; 261];
        // A share whose server is gone would keep everyone waiting.
        if kind != DRIVE_REMOTE {
            // SAFETY: as above, and the length of `label` is passed along.
            let volume =
                unsafe { GetVolumeInformationW(&root, Some(&mut label), None, None, None, None) };
            // Without a disk in it. Other drives may just be locked.
            if volume.is_err() && matches!(kind, DRIVE_CDROM | DRIVE_REMOVABLE) {
                return None;
            }
        }
        let label = String::from_utf16_lossy(&label);
        let name = match label.split('\0').next() {
            None | Some("") => path.clone(),
            Some(label) => format!("{path} ({label})"),
        };
        Some(Entry {
            name,
            path,
            is_dir: true,
            size: 0,
            modified_unix: 0,
        })
    });
    let drives = drives.collect();
    if quiet.is_ok() {
        // SAFETY: no preconditions.
        let _ = unsafe { SetThreadErrorMode(mode, None) };
    }
    drives
}

async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> T + Send + 'static,
) -> Result<T, FileError> {
    let done = tokio::task::spawn_blocking(task).await;
    Ok(done.map_err(io::Error::other)?)
}

async fn list(
    State(host): State<Arc<Host>>,
    Query(target): Query<Target>,
) -> Result<Response, FileError> {
    let access = &host.files;
    let full = *access == FileAccess::FullSystem;
    let shortcuts = if full {
        blocking(shortcuts).await?
    } else {
        Vec::new()
    };
    #[cfg(windows)]
    if full && target.path.is_empty() {
        let listing = Listing {
            current_path: String::new(),
            parent_path: None,
            shortcuts,
            entries: blocking(drives).await?,
        };
        return Ok(Json(listing).into_response());
    }
    let asked = if full && target.path.is_empty() {
        "/"
    } else {
        &target.path
    };
    let named = access.locate(asked)?;
    let mut found = tokio::fs::read_dir(access.resolve(named.clone()).await?).await?;
    let mut entries = Vec::new();
    loop {
        let entry = match found.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(e) => {
                log::warn!("listing only a part of {}: {e}", named.display());
                break;
            }
        };
        // Follows links as a download would, leaving out broken ones and those that lead away.
        let Ok(path) = access.resolve(entry.path()).await else {
            continue;
        };
        let Ok(meta) = tokio::fs::metadata(path).await else {
            continue;
        };
        entries.push(Entry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: access.shown(&named.join(entry.file_name())),
            is_dir: meta.is_dir(),
            size: if meta.is_file() { meta.len() } else { 0 },
            modified_unix: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs()),
        });
    }
    entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
    let listing = Listing {
        current_path: access.shown(&named),
        parent_path: access.parent(&named),
        shortcuts,
        entries,
    };
    Ok(Json(listing).into_response())
}

async fn download(
    State(host): State<Arc<Host>>,
    Extension(permissions): Extension<Permissions>,
    Query(target): Query<Target>,
) -> Result<Response, FileError> {
    let path = host.files.resolve(host.files.locate(&target.path)?).await?;
    // Before opening, which would block on a pipe.
    if !tokio::fs::metadata(&path).await?.is_file() {
        return Err(FileError(StatusCode::BAD_REQUEST, "not a file"));
    }
    let file = tokio::fs::File::open(&path).await?;
    let size = file.metadata().await?.len();
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream".to_string()),
        (header::CONTENT_LENGTH, size.to_string()),
    ];
    // A file that grows meanwhile must not outrun its announced length.
    let chunks = ReaderStream::with_capacity(file.take(size), 256 << 10);
    let body = Body::from_stream(chunks.map(move |chunk| {
        if permissions.borrow().files {
            chunk
        } else {
            Err(io::Error::other(TURNED_OFF.1))
        }
    }));
    Ok((headers, body).into_response())
}

/// Gives an upload its name. Never replaces a file.
fn publish(temp: NamedTempFile, dest: &Path) -> io::Result<()> {
    let Err(refused) = temp.persist_noclobber(dest) else {
        return Ok(());
    };
    if refused.error.kind() == io::ErrorKind::AlreadyExists {
        return Err(refused.error);
    }
    // Some drives, such as exFAT ones on a Mac, cannot do that at once. This takes the name first.
    std::fs::File::create_new(dest)?;
    refused.file.persist(dest).map(drop).map_err(|e| {
        let _ = std::fs::remove_file(dest);
        e.error
    })
}

/// Stores the request body as a new file in an existing folder. Never replaces a file.
async fn upload(
    State(host): State<Arc<Host>>,
    Extension(permissions): Extension<Permissions>,
    Query(target): Query<Target>,
    body: Body,
) -> Result<Response, FileError> {
    const NO_NAME: FileError = FileError(StatusCode::BAD_REQUEST, "no file name");
    let path = host.files.locate(&target.path)?;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(NO_NAME);
    };
    if matches!(&host.files, FileAccess::Jailed(root) if path == *root) {
        return Err(NO_NAME);
    }
    let dir = host.files.resolve(parent.into()).await?;
    let dest = dir.join(name);
    if tokio::fs::symlink_metadata(&dest).await.is_ok() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
    }

    // Deleted when dropped, so an upload that breaks off leaves nothing behind.
    let temp = tempfile::Builder::new()
        .prefix(".iris-upload-")
        .tempfile_in(&dir)?;
    let mut file = tokio::fs::File::from_std(temp.reopen()?);
    let mut size = 0;
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk =
            chunk.map_err(|_| FileError(StatusCode::BAD_REQUEST, "the upload broke off"))?;
        let written = if permissions.borrow().files {
            file.write_all(&chunk).await.map_err(FileError::from)
        } else {
            Err(TURNED_OFF)
        };
        if let Err(e) = written {
            // Closing on a client that is still sending could cost it this answer.
            tokio::spawn(async move { while let Some(Ok(_)) = chunks.next().await {} });
            return Err(e);
        }
        size += chunk.len();
    }
    file.sync_all().await?;
    drop(file);
    publish(temp, &dest)?;
    let created = Json(serde_json::json!({ "size": size }));
    Ok((StatusCode::CREATED, created).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_refuses_paths_that_leave_the_root() {
        let root = Path::new("root");
        for ok in ["", ".", "a", "a/b.txt", "./a", "..a"] {
            assert!(join(root, ok).is_ok_and(|p| p.starts_with(root)), "{ok}");
        }
        for bad in ["..", "../x", "a/../../x", "a/..", "/etc/passwd"] {
            assert!(join(root, bad).is_err(), "{bad}");
        }
        #[cfg(windows)]
        for bad in [r"..\x", r"C:\x", "C:x", r"\\srv\share", r"\x", "a.txt:b"] {
            assert!(join(root, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn full_access_takes_only_plain_absolute_paths() {
        #[cfg(windows)]
        let (good, bad) = (
            [(r"C:\", r"C:\"), ("C:/a//b/", r"C:\a\b")],
            ["C:", "C:a", r"\a", r"C:\a\..\b", r"C:\a.txt:b"],
        );
        #[cfg(not(windows))]
        let (good, bad) = ([("/", "/"), ("/a//b/", "/a/b")], ["~", "/a/../b"]);
        for (path, expected) in good {
            let located = absolute(path).ok().unwrap();
            assert_eq!(FileAccess::FullSystem.shown(&located), expected);
        }
        for path in bad.into_iter().chain(["", ".", "a"]) {
            assert!(absolute(path).is_err(), "{path}");
        }
    }

    #[test]
    fn up_ends_at_the_top() {
        let climb = |access: FileAccess, from: &str| {
            let mut at = from.to_owned();
            let mut seen = Vec::new();
            while let Some(up) = access.parent(&access.locate(&at).ok().unwrap()) {
                seen.push(up.clone());
                if up.is_empty() {
                    break;
                }
                at = up;
            }
            seen
        };
        #[cfg(windows)]
        assert_eq!(
            climb(FileAccess::FullSystem, r"C:\Users\Foo"),
            [r"C:\Users", r"C:\", ""]
        );
        #[cfg(not(windows))]
        assert_eq!(climb(FileAccess::FullSystem, "/Users/foo"), ["/Users", "/"]);
        assert_eq!(climb(FileAccess::Jailed("root".into()), "a/b"), ["a", "."]);
    }

    #[cfg(windows)]
    #[test]
    fn drives_include_the_system_drive() {
        let drives = drives();
        let system = drives.iter().find(|d| d.path == r"C:\").unwrap();
        assert!(system.is_dir && system.name.starts_with(r"C:\"));
    }

    #[test]
    fn publishing_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a");
        let upload = |text: &str| {
            let temp = NamedTempFile::new_in(dir.path()).unwrap();
            std::fs::write(temp.path(), text).unwrap();
            publish(temp, &dest)
        };
        upload("first").unwrap();
        let refused = upload("second").unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&dest).unwrap(), b"first");
    }
}
