//! File transfer over HTTP next to the session, confined to the shared folder.

use std::{
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};

use axum::{
    body::Body,
    extract::{Query, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

use crate::server::Host;

pub(crate) fn routes(host: Arc<Host>) -> Router<Arc<Host>> {
    Router::new()
        .route("/files/list", get(list))
        .route("/files/download", get(download))
        .route("/files/upload", put(upload))
        .route_layer(middleware::from_fn_with_state(host, require_session))
}

async fn require_session(State(host): State<Arc<Host>>, request: Request, next: Next) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
    if !token.is_some_and(|t| host.is_session_token(t)) {
        return FileError(StatusCode::UNAUTHORIZED, "no such session").into_response();
    }
    next.run(request).await
}

struct FileError(StatusCode, &'static str);

const OUTSIDE: FileError = FileError(StatusCode::FORBIDDEN, "outside the shared folder");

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
            io::ErrorKind::PermissionDenied => Self(StatusCode::FORBIDDEN, "access denied"),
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
    /// Relative to the shared folder.
    #[serde(default)]
    path: String,
}

/// Joins a client's path to `root`, refusing any that could name something elsewhere.
/// Symlinks are not checked yet; that takes [`inside`].
fn join(root: &Path, path: &str) -> Result<PathBuf, FileError> {
    let mut joined = root.to_path_buf();
    for part in Path::new(path).components() {
        match part {
            // On Windows a colon opens an alternate data stream.
            Component::Normal(p) if !(cfg!(windows) && p.to_string_lossy().contains(':')) => {
                joined.push(p)
            }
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
    is_dir: bool,
    size: u64,
    modified_unix: u64,
}

async fn list(
    State(host): State<Arc<Host>>,
    Query(target): Query<Target>,
) -> Result<Response, FileError> {
    let dir = inside(&host.files_root, &join(&host.files_root, &target.path)?).await?;
    let mut entries = Vec::new();
    let mut found = tokio::fs::read_dir(&dir).await?;
    while let Some(entry) = found.next_entry().await? {
        // Follows links as a download would, leaving out broken ones and those that lead away.
        let Ok(path) = inside(&host.files_root, &entry.path()).await else {
            continue;
        };
        let Ok(meta) = tokio::fs::metadata(path).await else {
            continue;
        };
        entries.push(Entry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: meta.is_dir(),
            size: if meta.is_file() { meta.len() } else { 0 },
            modified_unix: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs()),
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(serde_json::json!({ "entries": entries })).into_response())
}

async fn download(
    State(host): State<Arc<Host>>,
    Query(target): Query<Target>,
) -> Result<Response, FileError> {
    let path = inside(&host.files_root, &join(&host.files_root, &target.path)?).await?;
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
    let body = Body::from_stream(ReaderStream::with_capacity(file.take(size), 256 << 10));
    Ok((headers, body).into_response())
}

/// Stores the request body as a new file in an existing folder. Never replaces a file.
async fn upload(
    State(host): State<Arc<Host>>,
    Query(target): Query<Target>,
    body: Body,
) -> Result<Response, FileError> {
    let path = join(&host.files_root, &target.path)?;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(OUTSIDE);
    };
    if path == host.files_root {
        return Err(FileError(StatusCode::BAD_REQUEST, "no file name"));
    }
    let dir = inside(&host.files_root, parent).await?;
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
        if let Err(e) = file.write_all(&chunk).await {
            // Closing on a client that is still sending could cost it this answer.
            tokio::spawn(async move { while let Some(Ok(_)) = chunks.next().await {} });
            return Err(e.into());
        }
        size += chunk.len();
    }
    file.sync_all().await?;
    drop(file);
    temp.persist_noclobber(&dest).map_err(|e| e.error)?;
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
}
