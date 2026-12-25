//! File transfer over HTTPS with the host of a session.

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
use crate::views::files_drawer::{Direction, FileEntry, FileTransferEvent, FileTransferRequest};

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
            let entries = list(session, &path).await;
            let _ = events.send(FileTransferEvent::Listed { path, entries });
            return;
        }
        FileTransferRequest::Upload { from, to_folder } => {
            upload(session, from, to_folder, progress).await
        }
        FileTransferRequest::Download { from, to } => download(session, &from, &to, progress).await,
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
    fn start(&self, name: &str, direction: Direction, total_bytes: u64, destination: String) {
        let _ = self.events.send(FileTransferEvent::Started {
            id: self.id,
            name: name.into(),
            direction,
            total_bytes,
            destination,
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

async fn list(session: &FileSession, path: &[String]) -> Result<Vec<FileEntry>, String> {
    #[derive(Deserialize)]
    struct Listing {
        entries: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        name: String,
        is_dir: bool,
        size: u64,
    }
    let answer = send(session, Method::GET, "list", path, None).await?;
    let json = read_json(answer.response).await?;
    let listing: Listing = serde_json::from_slice(&json).map_err(message)?;
    let entries = listing.entries.into_iter().map(|entry| FileEntry {
        name: entry.name,
        is_dir: entry.is_dir,
        size: entry.size,
    });
    Ok(entries.collect())
}

async fn upload(
    session: &FileSession,
    from: PathBuf,
    mut to: Vec<String>,
    mut progress: Progress,
) -> Result<(), String> {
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
    let destination = to.last().map_or("the host", String::as_str).to_owned();
    progress.start(&name, Direction::Upload, size, destination);
    let (file, size) = opened.map_err(message)?;

    to.push(name);
    // A file that grows meanwhile must not outrun its announced length.
    let chunks = ReaderStream::with_capacity(file.take(size), CHUNK).map(move |chunk| {
        let chunk = chunk?;
        progress.add(chunk.len());
        Ok(Frame::data(chunk))
    });
    let body = StreamBody::new(chunks).boxed_unsync();
    send(session, Method::PUT, "upload", &to, Some((body, size))).await?;
    Ok(())
}

/// Replaces `to` only once the whole file is here.
async fn download(
    session: &FileSession,
    from: &[String],
    to: &Path,
    mut progress: Progress,
) -> Result<(), String> {
    let answer = send(session, Method::GET, "download", from, None).await;
    let length = answer.as_ref().ok().and_then(|answer| {
        let length = answer.response.headers().get(CONTENT_LENGTH)?;
        length.to_str().ok()?.parse().ok()
    });
    let name = from.last().map_or("", String::as_str);
    progress.start(
        name,
        Direction::Download,
        length.unwrap_or(0),
        to.display().to_string(),
    );
    let mut answer = answer?;

    let folder = to.parent().ok_or("Choose a file name")?;
    let temp = tempfile::NamedTempFile::new_in(folder).map_err(message)?;
    let mut file = File::from_std(temp.reopen().map_err(message)?);
    while let Some(frame) = answer.response.frame().await {
        if let Ok(data) = frame.map_err(message)?.into_data() {
            file.write_all(&data).await.map_err(message)?;
            progress.add(data.len());
        }
    }
    file.sync_all().await.map_err(message)?;
    drop(file);
    temp.persist(to).map_err(message)?;
    Ok(())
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
    path: &[String],
    body: Option<(Body, u64)>,
) -> Result<Answer, String> {
    let path: String = form_urlencoded::byte_serialize(path.join("/").as_bytes()).collect();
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
