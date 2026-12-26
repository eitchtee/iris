//! File transfer over HTTPS with the host of a session.
//!
//! shortcut: the requests are a copy of `iris-app/src/backends/files.rs`, see [`crate::client`].

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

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
use tokio::sync::{watch, Notify};
use tokio::time::timeout;
use tokio_rustls::{client::TlsStream, TlsConnector};
use tokio_util::io::ReaderStream;
use tokio_util::task::AbortOnDropHandle;

use crate::client::{tls_config, ConnectedHost, PinnedCert, STEP_TIMEOUT};

pub const NOT_CONNECTED: &str = "There is no connection to the host";
const CHUNK: usize = 256 << 10;
/// Far more than any folder listing needs.
const MAX_JSON: usize = 32 << 20;

type Body = UnsyncBoxBody<Bytes, std::io::Error>;

/// What requests of one connection need.
#[derive(Clone)]
pub struct FileSession {
    /// `host:port`.
    address: String,
    cert_sha256: [u8; 32],
    token: String,
}

impl FileSession {
    pub fn new(host: &ConnectedHost) -> Option<Self> {
        Some(Self {
            address: host.address.clone(),
            cert_sha256: host.cert_sha256,
            token: host.session_token.clone()?,
        })
    }
}

/// Gives up as soon as the connection changes, because its token is void then. A request has no
/// time limit of its own.
pub async fn while_connected<T, F>(
    mut connection: watch::Receiver<Option<FileSession>>,
    request: impl FnOnce(FileSession) -> F,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    let session = connection.borrow_and_update().clone();
    let session = session.ok_or(NOT_CONNECTED)?;
    tokio::select! {
        result = request(session) => result,
        _ = connection.changed() => Err("The connection to the host was lost".into()),
    }
}

/// The host's own JSON.
pub async fn list(session: &FileSession, path: &str) -> Result<String, String> {
    let answer = send(session, Method::GET, "list", path, None).await?;
    String::from_utf8(read_json(answer.response).await?.into()).map_err(message)
}

/// Leaves an incomplete file behind if it fails.
pub async fn download(session: &FileSession, from: &str, to: &Path) -> Result<(), String> {
    let mut answer = send(session, Method::GET, "download", from, None).await?;
    let mut file = File::create(to).await.map_err(message)?;
    while let Some(frame) = answer.response.frame().await {
        if let Ok(data) = frame.map_err(message)?.into_data() {
            file.write_all(&data).await.map_err(message)?;
        }
    }
    file.flush().await.map_err(message)
}

pub async fn upload(session: &FileSession, from: &Path, to: &str) -> Result<(), String> {
    let file = File::open(from).await.map_err(message)?;
    let size = file.metadata().await.map_err(message)?.len();
    // A file that grows meanwhile must not outrun its announced length.
    let chunks = ReaderStream::with_capacity(file.take(size), CHUNK);
    let body = StreamBody::new(chunks.map(|chunk| chunk.map(Frame::data))).boxed_unsync();
    send(session, Method::PUT, "upload", to, Some((body, size))).await?;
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

    let stream = timeout(STEP_TIMEOUT, connect(session))
        .await
        .map_err(|_| "The host did not answer in time")??;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(message)?;
    let connection = AbortOnDropHandle::new(tokio::spawn(async move {
        // The request and the response body report its errors.
        let _ = connection.await;
    }));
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

async fn connect(session: &FileSession) -> Result<TlsStream<TcpStream>, String> {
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
    use iris_proto::auth::content_sha256;
    use rustls::pki_types::PrivateKeyDer;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::client::ring_provider;

    /// Answers one request, and returns its head and body.
    async fn host(answer: &'static str) -> (FileSession, JoinHandle<(String, String)>) {
        let cert = rcgen::generate_simple_self_signed(["iris".to_owned()]).unwrap();
        let der = cert.cert.der().clone();
        let key = PrivateKeyDer::try_from(cert.key_pair.serialize_der()).unwrap();
        let session_cert = content_sha256(&der);
        let config = rustls::ServerConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let session = FileSession {
            address: listener.local_addr().unwrap().to_string(),
            cert_sha256: session_cert,
            token: "t0k".into(),
        };
        let served = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = TlsAcceptor::from(Arc::new(config));
            let Ok(mut stream) = acceptor.accept(tcp).await else {
                return Default::default();
            };
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let mut body = Vec::new();
            if head.contains("expect: 100-continue") && answer.starts_with("HTTP/1.1 2") {
                let go_on = b"HTTP/1.1 100 Continue\r\n\r\n";
                stream.write_all(go_on).await.unwrap();
                let (_, length) = head.split_once("content-length: ").unwrap();
                let length = length.lines().next().unwrap().parse().unwrap();
                body.resize(length, 0);
                stream.read_exact(&mut body).await.unwrap();
            }
            stream.write_all(answer.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
            (head, String::from_utf8(body).unwrap())
        });
        (session, served)
    }

    #[tokio::test]
    async fn requests_look_as_the_host_expects_them() {
        let (session, served) = host("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await;
        assert_eq!(list(&session, r"C:\a b&c").await.unwrap(), "{}");
        let (head, _) = served.await.unwrap();
        assert!(head.starts_with("get /files/list?path=c%3a%5ca+b%26c http/1.1\r\n"));
        assert!(head.contains("authorization: bearer t0k\r\n"));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        let (session, _) = host("HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello").await;
        download(&session, "/a", &file).await.unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"hello");

        // Nobody asks for the body of an empty file.
        for content in ["hello", ""] {
            std::fs::write(&file, content).unwrap();
            let (session, served) = host("HTTP/1.1 201 Created\r\ncontent-length: 0\r\n\r\n").await;
            upload(&session, &file, "/b").await.unwrap();
            let (head, body) = served.await.unwrap();
            assert!(head.starts_with("put /files/upload?path=%2fb http/1.1\r\n"));
            assert_eq!(body, content);
        }
    }

    #[tokio::test]
    async fn failures_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "hello").unwrap();
        let refusal = "HTTP/1.1 403 Forbidden\r\ncontent-length: 40\r\n\r\n\
                       {\"error\": \"file transfer is turned off\"}";
        let (session, _) = host(refusal).await;
        let refused = upload(&session, &file, "/b").await.unwrap_err();
        assert_eq!(refused, "The host refused: file transfer is turned off");

        let (session, _) = host("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nhello").await;
        assert!(download(&session, "/a", &file).await.is_err());

        let (mut session, _) = host("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await;
        session.cert_sha256 = [0; 32];
        assert!(list(&session, "").await.is_err());
    }

    #[tokio::test]
    async fn a_request_ends_with_its_connection() {
        let session = FileSession {
            address: String::new(),
            cert_sha256: [0; 32],
            token: String::new(),
        };
        let connection = watch::Sender::new(Some(session));
        let stuck = while_connected::<(), _>(connection.subscribe(), |_| std::future::pending());
        let (ended, _) = tokio::join!(stuck, async { connection.send_replace(None) });
        assert!(ended.is_err());
        let refused = while_connected(connection.subscribe(), |_| async { Ok(()) }).await;
        assert_eq!(refused.unwrap_err(), NOT_CONNECTED);
    }
}
