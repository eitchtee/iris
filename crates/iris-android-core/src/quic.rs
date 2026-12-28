//! The optional QUIC connection that takes video, sound, gamepads and mouse movement off the
//! WebSocket.
//!
//! shortcut: a copy of `iris-app/src/quic.rs`, see [`crate::client`].

use std::collections::BTreeMap;
use std::future::pending;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use iris_proto::frame::BinaryFrame;
use iris_proto::protocol::{MediaTransport, QUIC_ALPN, QUIC_ATTACHED};
use quinn::crypto::rustls::QuicClientConfig;
use quinn::udp::UdpSocketState;
use quinn::{ClientConfig, Connection, Endpoint, EndpointConfig, TokioRuntime, TransportConfig};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::client::{
    tls_config, ClientEvent, MediaTransportPref, Newest, PinnedCert, PING_INTERVAL, SILENCE_LIMIT,
};

/// Networks that block UDP mostly just drop it.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_FRAME: usize = 32 << 20;
/// Room for a few large keyframes. Windows gives 64 KB, which overflow when the client is busy.
const RECEIVE_BUFFER: usize = 2 << 20;
/// Pictures on their way, and some sound. A client that is this far behind slows the host down.
const MAX_STREAMS: u32 = 64;
/// 10 ms of the microphone. The usual 20 ms are too large for a datagram.
const MIC_DATAGRAM: usize = 960;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// What it takes to attach to a session.
pub(crate) struct QuicLink {
    address: SocketAddr,
    cert_sha256: [u8; 32],
    token: String,
}

impl QuicLink {
    pub fn new(
        address: Option<SocketAddr>,
        cert_sha256: [u8; 32],
        token: Option<&str>,
    ) -> Option<Self> {
        Some(Self {
            address: address?,
            cert_sha256,
            token: token?.into(),
        })
    }

    async fn attach(&self) -> Result<Connection, Error> {
        // The certificate that the WebSocket got.
        let mut tls = tls_config(Arc::new(PinnedCert::new(Some(self.cert_sha256))))?;
        tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
        let mut transport = TransportConfig::default();
        transport
            // The host settles for the shorter limit of the two.
            .max_idle_timeout(Some(SILENCE_LIMIT.try_into()?))
            .keep_alive_interval(Some(PING_INTERVAL))
            .max_concurrent_uni_streams(MAX_STREAMS.into());
        let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
        config.transport_config(Arc::new(transport));

        let any: SocketAddr = if self.address.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let socket = UdpSocket::bind(any)?;
        // Works with less, too.
        let _ = UdpSocketState::new((&socket).into())
            .and_then(|state| state.set_recv_buffer_size((&socket).into(), RECEIVE_BUFFER));
        // Lives on for as long as the connection.
        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            None,
            socket,
            Arc::new(TokioRuntime),
        )?;
        // Nobody looks at the name.
        let connection = endpoint.connect_with(config, self.address, "iris")?.await?;
        let (mut token, mut answer) = connection.open_bi().await?;
        token.write_all(self.token.as_bytes()).await?;
        token.finish()?;
        if answer.read_to_end(QUIC_ATTACHED.len()).await? != QUIC_ATTACHED {
            return Err("the host did not accept the token".into());
        }
        Ok(connection)
    }
}

/// Keeps `active` as the user wants it, and passes on what arrives. Without QUIC, the host sends
/// media over the WebSocket by itself. Never returns.
pub(crate) async fn run(
    link: Option<QuicLink>,
    mut wanted: watch::Receiver<MediaTransportPref>,
    active: &watch::Sender<Option<Connection>>,
    newest: &Newest,
    events: &mpsc::Sender<ClientEvent>,
) {
    let Some(link) = link else {
        return pending().await;
    };
    loop {
        let allowed = wanted.wait_for(|pref| *pref != MediaTransportPref::Tcp);
        if allowed.await.is_err() {
            return pending().await;
        }
        let mut stop = wanted.clone();
        let media = async {
            let connection = timeout(ATTACH_TIMEOUT, link.attach()).await??;
            active.send_replace(Some(connection.clone()));
            let attached = ClientEvent::MediaTransport(MediaTransport::Quic);
            let _ = events.send(attached).await;
            receive(&connection, newest, events).await
        };
        let failed = tokio::select! {
            Err::<(), Error>(_) = media => true,
            _ = stop.wait_for(|pref| *pref == MediaTransportPref::Tcp) => false,
        };
        if let Some(connection) = active.send_replace(None) {
            connection.close(0u32.into(), b"");
        }
        let detached = ClientEvent::MediaTransport(MediaTransport::Tcp);
        let _ = events.send(detached).await;
        // Not again by itself: a connection that breaks repeatedly is worse than TCP.
        if failed && wanted.changed().await.is_err() {
            return pending().await;
        }
    }
}

/// Sends 48 kHz mono `i16` samples in datagrams, because sound that is sent again comes too late.
/// Returns whether that worked.
pub(crate) fn send_mic(connection: &Connection, pcm: &Bytes) -> bool {
    pcm.chunks(MIC_DATAGRAM).all(|part| {
        let data = pcm.slice_ref(part);
        let mut buffer = BytesMut::new();
        BinaryFrame::Mic { data }.encode(&mut buffer);
        connection.send_datagram(buffer.freeze()).is_ok()
    })
}

/// Reads all streams at the same time, so that a lost packet holds up only what depends on it.
async fn receive(
    connection: &Connection,
    newest: &Newest,
    events: &mpsc::Sender<ClientEvent>,
) -> Result<(), Error> {
    let mut reads = JoinSet::new();
    let mut order = VideoOrder::default();
    let mut last_audio = 0;
    loop {
        let (index, data): (_, Bytes) = tokio::select! {
            datagram = connection.read_datagram() => (None, datagram?),
            stream = connection.accept_uni() => {
                let mut stream = stream?;
                reads.spawn(async move {
                    let data = stream.read_to_end(MAX_FRAME).await;
                    data.map(|data| (stream.id().index(), data))
                });
                continue;
            }
            Some(read) = reads.join_next() => {
                let (index, data) = read??;
                (Some(index), data.into())
            }
        };
        let (mut audio, mut video) = (None, None);
        match BinaryFrame::decode(data)? {
            BinaryFrame::Audio { timestamp_us, data } => {
                audio = Some(ClientEvent::AudioPacket { timestamp_us, data });
            }
            frame @ BinaryFrame::Video { .. } => video = Some(frame),
            BinaryFrame::GamepadRumble {
                index,
                low_freq,
                high_freq,
            } => {
                let rumble = ClientEvent::GamepadRumble {
                    index,
                    low_freq,
                    high_freq,
                };
                events.send(rumble).await?;
            }
            _ => {}
        }
        if let Some(sound) = audio {
            // Sound that comes too late is left out.
            if index.is_none_or(|index| index >= last_audio) {
                last_audio = index.unwrap_or(last_audio);
                events.send(sound).await?;
            }
        }
        let Some(index) = index else { continue };
        for frame in order.finished(index, video) {
            if newest.admits(&frame) {
                events.send(ClientEvent::VideoFrame(frame)).await?;
            }
        }
    }
}

/// Puts video back in the order it was sent in, because each picture builds on the one before. Only
/// a keyframe doesn't have to wait, and makes everything before it obsolete.
#[derive(Default)]
struct VideoOrder {
    /// Stream that is due.
    next: u64,
    /// Later streams that have finished. `None` for those without video.
    early: BTreeMap<u64, Option<BinaryFrame>>,
}

impl VideoOrder {
    /// Takes what the stream `index` brought, and returns the frames that are due now.
    fn finished(&mut self, index: u64, frame: Option<BinaryFrame>) -> Vec<BinaryFrame> {
        if index < self.next {
            return Vec::new();
        }
        if matches!(frame, Some(BinaryFrame::Video { keyframe: true, .. })) {
            self.next = index;
            self.early = self.early.split_off(&index);
        }
        self.early.insert(index, frame);
        let mut due = Vec::new();
        while let Some(frame) = self.early.remove(&self.next) {
            self.next += 1;
            due.extend(frame);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use iris_proto::protocol::VideoCodec;

    use super::*;

    #[test]
    fn video_waits_for_what_it_builds_on_but_keyframes_do_not() {
        let mut order = VideoOrder::default();
        let mut finish = |index: u64, keyframe: Option<bool>| -> Vec<u64> {
            let frame = keyframe.map(|keyframe| BinaryFrame::Video {
                keyframe,
                codec: VideoCodec::H264,
                timestamp_us: index,
                display_gen: 1,
                data: Bytes::new(),
            });
            let due = order.finished(index, frame).into_iter();
            due.map(|frame| match frame {
                BinaryFrame::Video { timestamp_us, .. } => timestamp_us,
                _ => unreachable!(),
            })
            .collect()
        };
        let (key, delta, sound) = (Some(true), Some(false), None);
        assert_eq!(finish(0, key), [0]);
        assert!(finish(2, delta).is_empty());
        assert!(finish(3, sound).is_empty());
        assert_eq!(finish(1, delta), [1, 2]);
        assert_eq!(finish(4, delta), [4]);

        assert!(finish(6, delta).is_empty());
        assert!(finish(9, delta).is_empty());
        assert_eq!(finish(8, key), [8, 9]);
        // Too late now.
        assert!(finish(5, delta).is_empty());
        assert!(finish(7, delta).is_empty());
        assert_eq!(finish(10, delta), [10]);
    }
}
