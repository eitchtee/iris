//! The optional QUIC connection for media. A session's client attaches it with the session's token.

use std::{
    collections::BTreeMap,
    io,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use iris_proto::protocol::QUIC_ATTACHED;
use parking_lot::Mutex;
use quinn::{
    congestion::BbrConfig, crypto::rustls::QuicServerConfig, AckFrequencyConfig, Connection,
    Endpoint, EndpointConfig, Incoming, SendStream, ServerConfig, TokioRuntime, TransportConfig,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    sync::{mpsc, Notify},
    time::timeout,
};
use tokio_rustls::rustls;

use crate::{server::Host, session::SILENCE_TIMEOUT};

/// For the TLS handshake and the token together.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TOKEN: usize = 128;
/// Input frames are tiny, and 20 ms of a microphone have 1920 bytes.
const MAX_INPUT: usize = 4 << 10;
/// Room for whole keyframes on fast connections. [`Deliveries`] keeps slow ones from filling it.
const SEND_WINDOW: u64 = 4 << 20;
/// How much longer than the quickest a picture may be on its way before no more are sent. A few
/// have to be, or slow connections would idle between pictures.
const MOST_LATE: Duration = Duration::from_millis(50);
/// The quickest picture counts for this long at most, and at least for half of it: the way to a
/// client can get longer.
const QUICKEST_FOR: Duration = Duration::from_secs(4);

/// Listens on the UDP port at `addr`, on both address families if TCP does.
pub(crate) fn bind(addr: SocketAddr, tls: rustls::ServerConfig) -> io::Result<Endpoint> {
    let crypto = QuicServerConfig::try_from(tls).map_err(io::Error::other)?;
    let mut transport = TransportConfig::default();
    let mut acks = AckFrequencyConfig::default();
    // The usual 25 ms would look like a slow connection.
    acks.max_ack_delay(Some(Duration::from_millis(2)));
    transport
        // The bitrate follows the connection already. Others take each lost packet for a full
        // connection, and get next to nothing through a bad Wi-Fi.
        .congestion_controller_factory(Arc::new(BbrConfig::default()))
        .ack_frequency_config(Some(acks))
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

/// A picture that has arrived.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Delivery {
    pub bytes: usize,
    pub arrived: Instant,
    /// How much longer than the quickest one it took. That is how long it waited for others.
    pub late: Duration,
}

/// Follows the pictures that are sent over QUIC, for the encoder to go by.
#[derive(Default)]
pub(crate) struct Deliveries {
    state: Mutex<Pictures>,
    changed: Notify,
}

#[derive(Default)]
struct Pictures {
    /// The last picture went over QUIC.
    in_use: bool,
    count: u64,
    /// Since when each is on its way.
    sent: BTreeMap<u64, Instant>,
    /// The newest that has arrived.
    newest: u64,
    /// Of pictures that a newer one overtook.
    overtaken: usize,
    arrived: Vec<Delivery>,
    /// The least time one took, in this half of [`QUICKEST_FOR`] and the one before.
    quickest: [Option<Duration>; 2],
    half_since: Option<Instant>,
}

impl Pictures {
    fn quickest(&self) -> Duration {
        let quickest = self.quickest.iter().flatten().min();
        quickest.copied().unwrap_or_default()
    }

    fn arrived(&mut self, id: u64, bytes: usize, now: Instant) {
        let Some(sent) = self.sent.remove(&id) else {
            return;
        };
        if id < self.newest {
            // It waited for a lost packet, not for room.
            self.overtaken += bytes;
            return;
        }
        self.newest = id;
        let took = now - sent;
        let half_since = *self.half_since.get_or_insert(now);
        if now - half_since > QUICKEST_FOR / 2 {
            self.quickest = [None, self.quickest[0]];
            self.half_since = Some(now);
        }
        let quickest = self.quickest[0].map_or(took, |q| q.min(took));
        self.quickest[0] = Some(quickest);
        self.arrived.push(Delivery {
            bytes: bytes + std::mem::take(&mut self.overtaken),
            arrived: now,
            late: took - self.quickest(),
        });
    }

    /// Whether so much is on its way that another picture would only wait.
    fn full(&self, now: Instant) -> bool {
        // Before the first arrives, nothing is known.
        let limit = self.quickest() + MOST_LATE;
        let oldest = self.sent.first_key_value();
        self.quickest[0].is_some() && oldest.is_some_and(|(_, &sent)| now - sent > limit)
    }
}

impl Deliveries {
    /// What has arrived since the last call. `None` while pictures don't go over QUIC.
    pub fn take(&self) -> Option<Vec<Delivery>> {
        let mut state = self.state.lock();
        state.in_use.then(|| std::mem::take(&mut state.arrived))
    }

    /// The next picture goes over the WebSocket.
    pub fn stop(&self) {
        *self.state.lock() = Pictures::default();
    }
}

/// Returns once there is room for more. If the connection fails, the session notices by itself.
pub(crate) async fn send_video(connection: Connection, frame: Bytes, deliveries: Arc<Deliveries>) {
    let bytes = frame.len();
    let sent = Instant::now();
    let Ok(stream) = send(&connection, frame, 0).await else {
        return;
    };
    let id = {
        let mut state = deliveries.state.lock();
        state.in_use = true;
        state.count += 1;
        let id = state.count;
        state.sent.insert(id, sent);
        id
    };
    let watched = deliveries.clone();
    tokio::spawn(async move {
        let arrived = stream.stopped().await.is_ok();
        let mut state = watched.state.lock();
        if arrived {
            state.arrived(id, bytes, Instant::now());
        } else {
            state.sent.remove(&id);
        }
        drop(state);
        watched.changed.notify_one();
    });
    while deliveries.state.lock().full(Instant::now()) {
        deliveries.changed.notified().await;
    }
}

pub(crate) async fn send_audio(connection: Connection, frame: Bytes) {
    // PCM is too large for a datagram.
    if connection.send_datagram(frame.clone()).is_err() {
        let _ = send(&connection, frame, 1).await;
    }
}

async fn send(connection: &Connection, frame: Bytes, priority: i32) -> io::Result<SendStream> {
    let mut stream = connection.open_uni().await?;
    stream.set_priority(priority)?;
    stream.write_chunk(frame).await?;
    stream.finish()?;
    Ok(stream)
}
