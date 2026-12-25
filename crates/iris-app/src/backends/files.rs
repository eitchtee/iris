//! File transfer over HTTPS with the host of a session.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{stream, StreamExt};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, BodyStream, Empty, Limited, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{HeaderValue, AUTHORIZATION, CONTENT_LENGTH, EXPECT, HOST};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde::Deserialize;
use tempfile::NamedTempFile;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_util::io::ReaderStream;
use tokio_util::task::AbortOnDropHandle;

use crate::client::{tls_config, PinnedCert, STEP_TIMEOUT};
use crate::integration::{FileRequests, FileSession, FileTransferBridge};
use crate::views::files_drawer::{
    folder_label, join_remote, Direction, FileEntry, FileTransferEvent, FileTransferRequest,
    Listing, Shortcut,
};

const PARALLEL_TRANSFERS: usize = 3;
const CHUNK: usize = 256 << 10;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// Far more than any folder listing needs.
const MAX_JSON: usize = 32 << 20;

type Body = UnsyncBoxBody<Bytes, std::io::Error>;

pub struct HttpFiles(Handle);

impl HttpFiles {
    pub fn new(runtime: Handle) -> Self {
        Self(runtime)
    }
}

impl FileTransferBridge for HttpFiles {
    fn open(
        &self,
        session: FileSession,
        events: UnboundedSender<FileTransferEvent>,
    ) -> FileRequests {
        let (requests, receiver) = mpsc::unbounded_channel();
        self.0.spawn(serve(session, receiver, events));
        Box::new(move |request| {
            let _ = requests.send(request);
        })
    }
}

/// Returning drops `running`, which aborts what is left.
async fn serve(
    session: FileSession,
    mut requests: UnboundedReceiver<FileTransferRequest>,
    events: UnboundedSender<FileTransferEvent>,
) {
    let session = Arc::new(session);
    let slots = Arc::new(Semaphore::new(PARALLEL_TRANSFERS));
    let mut running = JoinSet::new();
    let mut id = 0;
    while let Some(request) = requests.recv().await {
        while running.try_join_next().is_some() {}
        id += 1;
        let session = session.clone();
        let slots = slots.clone();
        let progress = Progress {
            id,
            events: events.clone(),
            done_bytes: 0,
            reported: Instant::now(),
        };
        running.spawn(async move {
            // Browsing goes on while transfers wait for each other.
            let _slot = match &request {
                FileTransferRequest::List(_) => None,
                _ => slots.acquire().await.ok(),
            };
            handle(&session, request, progress).await;
        });
    }
}

async fn handle(session: &FileSession, request: FileTransferRequest, progress: Progress) {
    let id = progress.id;
    let events = progress.events.clone();
    let result = match request {
        FileTransferRequest::List(path) => {
            let listing = list(session, &path).await;
            let _ = events.send(FileTransferEvent::Listed { path, listing });
            return;
        }
        FileTransferRequest::Upload { from, to_folder } => {
            upload(session, from, &to_folder, progress).await
        }
        FileTransferRequest::Download { from, to_folder } => {
            download(session, &from, &to_folder, progress).await
        }
    };
    let _ = events.send(FileTransferEvent::Ended { id, result });
}

struct Progress {
    id: u64,
    events: UnboundedSender<FileTransferEvent>,
    done_bytes: u64,
    reported: Instant,
}

impl Progress {
    fn start(&self, name: &str, direction: Direction, total_bytes: u64) {
        let _ = self.events.send(FileTransferEvent::Started {
            id: self.id,
            name: name.into(),
            direction,
            total_bytes,
        });
    }

    fn add(&mut self, bytes: usize) {
        self.done_bytes += bytes as u64;
        if self.reported.elapsed() >= PROGRESS_INTERVAL {
            self.reported = Instant::now();
            let _ = self.events.send(FileTransferEvent::Progress {
                id: self.id,
                done_bytes: self.done_bytes,
            });
        }
    }
}

async fn list(session: &FileSession, path: &str) -> Result<Listing, String> {
    let answer = send(session, Method::GET, "list", path, None).await?;
    read_listing(&read_json(answer.response).await?, path)
}

fn read_listing(json: &[u8], asked: &str) -> Result<Listing, String> {
    #[derive(Deserialize)]
    struct Answer {
        current_path: Option<String>,
        parent_path: Option<String>,
        #[serde(default)]
        shortcuts: Vec<Place>,
        entries: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Place {
        label: String,
        path: String,
    }
    #[derive(Deserialize)]
    struct Entry {
        name: String,
        path: Option<String>,
        is_dir: bool,
        size: u64,
    }
    let answer: Answer = serde_json::from_slice(json).map_err(message)?;
    let (current_path, parent_path) = match answer.current_path {
        Some(current) => (current, answer.parent_path),
        // Hosts up to version 0.1.1 share a single folder and do not tell where in it this is.
        None if matches!(asked, "" | ".") => (".".into(), None),
        None => {
            let parent = asked.rsplit_once('/').map_or(".", |(parent, _)| parent);
            (asked.into(), Some(parent.into()))
        }
    };
    let entries = answer.entries.into_iter().map(|entry| {
        Ok(FileEntry {
            path: match entry.path {
                Some(path) => path,
                None => join_remote(&current_path, &entry.name)?,
            },
            name: entry.name,
            is_dir: entry.is_dir,
            size: entry.size,
        })
    });
    let shortcuts = answer.shortcuts.into_iter().map(|place| Shortcut {
        label: place.label,
        path: place.path,
    });
    Ok(Listing {
        entries: entries.collect::<Result<_, String>>()?,
        shortcuts: shortcuts.collect(),
        current_path,
        parent_path,
    })
}

async fn upload(
    session: &FileSession,
    from: PathBuf,
    to_folder: &str,
    mut progress: Progress,
) -> Result<String, String> {
    let name = from
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let opened = async {
        // Checked first, because opening a folder fails only on some systems.
        if tokio::fs::metadata(&from).await?.is_dir() {
            return Err(std::io::Error::other("Folders cannot be uploaded"));
        }
        let file = File::open(&from).await?;
        let size = file.metadata().await?.len();
        std::io::Result::Ok((file, size))
    }
    .await;
    let size = opened.as_ref().map_or(0, |(_, size)| *size);
    progress.start(&name, Direction::Upload, size);
    let (file, size) = opened.map_err(message)?;

    let to = join_remote(to_folder, &name)?;
    // A file that grows meanwhile must not outrun its announced length.
    let chunks = ReaderStream::with_capacity(file.take(size), CHUNK).map(move |chunk| {
        let chunk = chunk?;
        progress.add(chunk.len());
        Ok(Frame::data(chunk))
    });
    let body = StreamBody::new(chunks).boxed_unsync();
    send(session, Method::PUT, "upload", &to, Some((body, size))).await?;
    Ok(folder_label(to_folder).into())
}

/// `name` as a file name for this computer. The host chose it, so it must not lead elsewhere.
fn local_name(name: &str) -> String {
    let unsafe_char = |c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c);
    let name = name.replace(unsafe_char, "_");
    match name.trim_end_matches(['.', ' ']) {
        "" => "download".into(),
        name => name.into(),
    }
}

/// Moves a finished download to `folder`, numbering its name if that is taken.
fn save(mut temp: NamedTempFile, folder: &Path, name: &str) -> Result<PathBuf, String> {
    let name = local_name(name);
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name.as_str(), String::new()),
    };
    let mut to = folder.join(&name);
    for number in 1.. {
        match temp.persist_noclobber(&to) {
            Ok(_) => break,
            Err(taken) if taken.error.kind() == ErrorKind::AlreadyExists => temp = taken.file,
            Err(failed) => return Err(message(failed)),
        }
        to = folder.join(format!("{stem} ({number}){extension}"));
    }
    Ok(to)
}

/// The file gets its name only once all of it is here.
async fn download(
    session: &FileSession,
    from: &FileEntry,
    to_folder: &Path,
    mut progress: Progress,
) -> Result<String, String> {
    let answer = send(session, Method::GET, "download", &from.path, None).await;
    let length = answer.as_ref().ok().and_then(|answer| {
        let length = answer.response.headers().get(CONTENT_LENGTH)?;
        length.to_str().ok()?.parse().ok()
    });
    progress.start(&from.name, Direction::Download, length.unwrap_or(0));
    let mut answer = answer?;

    let temp = NamedTempFile::new_in(to_folder).map_err(message)?;
    let mut file = File::from_std(temp.reopen().map_err(message)?);
    while let Some(frame) = answer.response.frame().await {
        if let Ok(data) = frame.map_err(message)?.into_data() {
            file.write_all(&data).await.map_err(message)?;
            progress.add(data.len());
        }
    }
    file.sync_all().await.map_err(message)?;
    drop(file);
    let saved = save(temp, to_folder, &from.name)?;
    Ok(saved.display().to_string())
}

struct Answer {
    response: Response<Incoming>,
    /// Moves the bytes, so it has to live as long as the response.
    _connection: AbortOnDropHandle<()>,
}

/// Makes one request on a connection of its own. Anything but success is an error.
async fn send(
    session: &FileSession,
    method: Method,
    action: &str,
    path: &str,
    body: Option<(Body, u64)>,
) -> Result<Answer, String> {
    let path: String = form_urlencoded::byte_serialize(path.as_bytes()).collect();
    let (body, length) = body.unwrap_or_else(|| {
        let empty = Empty::new().map_err(|never| match never {});
        (empty.boxed_unsync(), 0)
    });
    // The body waits until the host asks for it. A host that refuses closes the connection, and
    // still writing to it then could fail before the refusal is read.
    let wanted = Arc::new(Notify::new());
    let asked = wanted.clone();
    let body = stream::once(async move {
        asked.notified().await;
        BodyStream::new(body)
    });
    let body = StreamBody::new(body.flatten()).boxed_unsync();
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/files/{action}?path={path}"))
        .header(HOST, &session.address)
        .header(AUTHORIZATION, format!("Bearer {}", session.token))
        .header(CONTENT_LENGTH, length)
        .body(body)
        .map_err(message)?;
    if length > 0 {
        let expect = HeaderValue::from_static("100-continue");
        request.headers_mut().insert(EXPECT, expect);
        hyper::ext::on_informational(&mut request, move |answer| {
            if answer.status() == StatusCode::CONTINUE {
                wanted.notify_one();
            }
        });
    }

    let connection = timeout(STEP_TIMEOUT, connect(session));
    let stream = connection
        .await
        .map_err(|_| "The host did not answer in time")??;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(message)?;
    let connection = AbortOnDropHandle::new(tokio::spawn(async move {
        // The request and the response body report its errors.
        let _ = connection.await;
    }));
    // No time limit: these requests end with their session, which notices a dead link.
    let response = sender.send_request(request).await.map_err(message)?;
    let status = response.status();
    if status.is_success() {
        return Ok(Answer {
            response,
            _connection: connection,
        });
    }
    if status == StatusCode::CONFLICT {
        return Err("The host already has a file with this name".into());
    }
    #[derive(Deserialize)]
    struct Refusal {
        error: String,
    }
    let reason = read_json(response).await?;
    Err(match serde_json::from_slice::<Refusal>(&reason) {
        Ok(refusal) => format!("The host refused: {}", refusal.error),
        Err(_) => format!("The host answered {status}"),
    })
}

async fn connect(
    session: &FileSession,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let host = session
        .address
        .rsplit_once(':')
        .map_or("", |(host, _)| host);
    // The name is not checked, the certificate is.
    let name = ServerName::try_from(host.trim_matches(['[', ']']).to_owned()).map_err(message)?;
    let tls = tls_config(Arc::new(PinnedCert::new(Some(session.cert_sha256)))).map_err(message)?;
    let tcp = TcpStream::connect(&session.address)
        .await
        .map_err(message)?;
    TlsConnector::from(Arc::new(tls))
        .connect(name, tcp)
        .await
        .map_err(message)
}

async fn read_json(response: Response<Incoming>) -> Result<Bytes, String> {
    let body = Limited::new(response.into_body(), MAX_JSON).collect().await;
    Ok(body.map_err(message)?.to_bytes())
}

fn message(error: impl ToString) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_hosts_can_still_be_browsed() {
        let json = br#"{"entries": [{"name": "b", "is_dir": true, "size": 0}]}"#;
        for (asked, current, parent, entry) in [
            ("", ".", None, "./b"),
            (".", ".", None, "./b"),
            ("./a", "./a", Some("."), "./a/b"),
        ] {
            let listing = read_listing(json, asked).unwrap();
            assert_eq!(listing.current_path, current);
            assert_eq!(listing.parent_path.as_deref(), parent);
            assert_eq!(listing.entries[0].path, entry);
        }
    }

    #[test]
    fn downloads_stay_in_their_folder_and_replace_nothing() {
        let dir = tempfile::tempdir().unwrap();
        for (name, expected) in [
            ("a.tar", "a.tar"),
            ("a.tar", "a (1).tar"),
            ("a.tar", "a (2).tar"),
            (".env", ".env"),
            (".env", ".env (1)"),
            (r"..\..\x", ".._.._x"),
            ("../c:d", ".._c_d"),
            ("..", "download"),
        ] {
            let temp = NamedTempFile::new_in(dir.path()).unwrap();
            let saved = save(temp, dir.path(), name).unwrap();
            assert_eq!(saved, dir.path().join(expected));
            assert!(saved.is_file());
        }
    }
}
