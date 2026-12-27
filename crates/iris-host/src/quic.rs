//! The optional QUIC connection for media. A session's client attaches it with the session's token.

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use iris_proto::protocol::QUIC_ATTACHED;
use quinn::{
    crypto::rustls::QuicServerConfig, Connection, Endpoint, EndpointConfig, Incoming, SendStream,
    ServerConfig, TokioRuntime, TransportConfig,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{sync::mpsc, time::timeout};
use tokio_rustls::rustls;

use crate::{server::Host, session::SILENCE_TIMEOUT};

/// For the TLS handshake and the token together.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TOKEN: usize = 128;
/// Input frames are tiny, and 20 ms of a microphone have 1920 bytes.
const MAX_INPUT: usize = 4 << 10;
/// How much may be on its way. More would queue up on a slow connection, where the encoder
/// should notice and lower the bitrate.
const SEND_WINDOW: u64 = 512 << 10;

/// Listens on the UDP port at `addr`, on both address families if TCP does.
pub(crate) fn bind(addr: SocketAddr, tls: rustls::ServerConfig) -> io::Result<Endpoint> {
    let crypto = QuicServerConfig::try_from(tls).map_err(io::Error::other)?;
    let mut transport = TransportConfig::default();
    transport
        .max_idle_timeout(Some(SILENCE_TIMEOUT.try_into().map_err(io::Error::other)?))
        .keep_alive_interval(Some(Duration::from_secs(1)))
        .send_window(SEND_WINDOW)
        // Older pictures first, because the next ones need them.
        .send_fairness(false)
        .max_concurrent_bidi_streams(1u32.into())
        .max_concurrent_uni_streams(16u32.into());
    let mut config = ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(Arc::new(transport));

    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    socket.bind(&addr.into())?;
    let runtime = Arc::new(TokioRuntime);
    Endpoint::new(
        EndpointConfig::default(),
        Some(config),
        socket.into(),
        runtime,
    )
}

/// Attaches clients to their sessions until the host stops.
pub(crate) async fn accept(host: Arc<Host>, endpoint: Endpoint) {
    while let Some(Some(incoming)) = host.cancel.run_until_cancelled(endpoint.accept()).await {
        let host = host.clone();
        tokio::spawn(async move {
            match timeout(ATTACH_TIMEOUT, attach(&host, incoming)).await {
                Ok(Ok(())) => {}
                Ok(Err(why)) => log::debug!("QUIC client refused: {why}"),
                Err(_) => log::debug!("QUIC client refused: timed out"),
            }
        });
    }
    endpoint.close(0u32.into(), b"");
    // Lets clients know, but not for longer than the user would wait.
    let _ = timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
}

async fn attach(host: &Host, incoming: Incoming) -> Result<(), String> {
    let connection = incoming.await.map_err(|e| e.to_string())?;
    let (mut answer, mut stream) = connection.accept_bi().await.map_err(|e| e.to_string())?;
    let token = stream
        .read_to_end(MAX_TOKEN)
        .await
        .map_err(|e| e.to_string())?;
    let Some(session) = host.media(&token) else {
        connection.close(1u32.into(), b"no such session");
        return Err("no such session".into());
    };
    answer
        .write_all(QUIC_ATTACHED)
        .await
        .map_err(|e| e.to_string())?;
    let _ = answer.finish();
    session
        .send(connection)
        .await
        .map_err(|_| "the session has just ended".into())
}

/// Passes on the frames a client sends, until the connection ends.
pub(crate) async fn read(connection: Connection, frames: mpsc::Sender<Bytes>) {
    loop {
        let frame = tokio::select! {
            datagram = connection.read_datagram() => match datagram {
                Ok(data) => data,
                Err(_) => return,
            },
            stream = connection.accept_uni() => match stream {
                Ok(mut stream) => match timeout(ATTACH_TIMEOUT, stream.read_to_end(MAX_INPUT)).await {
                    Ok(Ok(data)) => data.into(),
                    _ => continue,
                },
                Err(_) => return,
            },
        };
        if frames.send(frame).await.is_err() {
            return;
        }
    }
}

/// Returns once there is room for more. If the connection fails, the session notices by itself.
pub(crate) async fn send_video(connection: Connection, frame: Bytes) {
    let _ = send(&connection, frame, 0).await;
}

pub(crate) async fn send_audio(connection: Connection, frame: Bytes) {
    // PCM is too large for a datagram.
    if connection.send_datagram(frame.clone()).is_err() {
        let _ = send(&connection, frame, 1).await;
    }
}

async fn send(connection: &Connection, frame: Bytes, priority: i32) -> io::Result<()> {
    let mut stream: SendStream = connection.open_uni().await?;
    stream.set_priority(priority)?;
    stream.write_chunk(frame).await?;
    stream.finish()?;
    Ok(())
}
