//! Network client: TLS with certificates pinned on first use, the Iris handshake, and the
//! message loop.

use std::future::pending;
use std::net::Ipv6Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use iris_proto::auth::{content_sha256, DeviceId, DeviceIdentity};
use iris_proto::frame::BinaryFrame;
use iris_proto::hid::HidUsage;
use iris_proto::protocol::*;
use iris_proto::ProtoError;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use thiserror::Error;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{interval, timeout};
use tokio_tungstenite::tungstenite::{self, http::uri::Authority, Message};
use tokio_tungstenite::{connect_async_tls_with_config, Connector};

use crate::clipboard::ClipboardUpdate;
use crate::state::{StreamStats, DEFAULT_PORT};

pub(crate) const STEP_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(1);
/// The host answers every ping, so this much silence means the link is gone.
const SILENCE_LIMIT: Duration = Duration::from_secs(15);

const CAPABILITIES: Capabilities = Capabilities(
    Capabilities::GAME_MODE.0
        | Capabilities::MULTI_MONITOR.0
        | Capabilities::AUTO_FOLLOW.0
        | Capabilities::CLIPBOARD.0
        | Capabilities::FILE_TRANSFER.0
        | Capabilities::REMOTE_UNLOCK_SAS.0
        | Capabilities::FULL_HOTKEY_CAPTURE.0,
);

#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// From [`normalize_address`].
    pub address: String,
    pub identity: DeviceIdentity,
    pub device_name: String,
    /// Certificate trusted earlier. `None` trusts whichever one the host presents.
    pub pinned_cert: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedHost {
    pub name: String,
    pub device_id: DeviceId,
    /// Features both peers support.
    pub capabilities: Capabilities,
    pub cert_sha256: [u8; 32],
    /// Authorizes file requests until the session ends.
    pub session_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    /// The host is asking its user about this device.
    AwaitingApproval {
        host_name: String,
        host_id: DeviceId,
    },
    Connected(ConnectedHost),
    DisplayList(Vec<DisplayInfo>),
    DisplayChanged(DisplayInfo),
    VideoFrame(BinaryFrame),
    /// One Opus packet.
    AudioPacket(Bytes),
    Pong {
        rtt_ms: f32,
    },
    StreamStats(StreamStats),
    ClipboardUpdate(ClipboardUpdate),
    DesktopStateChanged(DesktopState),
    /// Always the last event.
    Disconnected(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClientCommand {
    SelectDisplay(String),
    SetFollowMode(FollowMode),
    RequestKeyframe,
    SetInputMode(InputMode),
    SendInput(InputEvent),
    SendRawMouse { dx: i32, dy: i32 },
    SendRawKey { hid_usage: HidUsage, down: bool },
    SendSas,
    WakeDisplay,
    SendClipboard(ClipboardUpdate),
    Disconnect,
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("Enter a host name or IP address, with a port if it is not {DEFAULT_PORT}")]
    InvalidAddress,
    #[error("The host did not answer in time")]
    TimedOut,
    #[error("The connection to the host was lost")]
    Closed,
    #[error(
        "This host's certificate changed since you last connected. If you expected that, \
         remove the saved device and connect again"
    )]
    CertificateChanged,
    #[error("The host speaks protocol version {0}, this app speaks {PROTOCOL_VERSION}")]
    ProtocolVersion(u32),
    #[error("The host rejected this device")]
    Rejected,
    #[error("The pairing request was declined")]
    PairingDeclined,
    #[error("The host sent an unexpected message during the handshake")]
    UnexpectedMessage,
    #[error("The host sent a malformed message: {0}")]
    Json(#[from] serde_json::Error),
    #[error("The host sent a malformed frame: {0}")]
    Frame(#[from] ProtoError),
    #[error("Connection failed: {0}")]
    WebSocket(#[from] tungstenite::Error),
}

/// Adds the default port and rejects anything that is not `host` or `host:port`.
pub fn normalize_address(input: &str) -> Result<String, ClientError> {
    let input = input.trim();
    let invalid = || ClientError::InvalidAddress;
    let bracketed = match input.parse::<Ipv6Addr>() {
        Ok(ip) => format!("[{ip}]"),
        Err(_) => input.to_owned(),
    };
    let authority: Authority = bracketed.parse().map_err(|_| invalid())?;
    let host = authority.host();
    // `Authority::port` hides ports that are out of range, and `host` skips user info.
    let port = match authority.as_str().strip_prefix(host) {
        Some("") => DEFAULT_PORT,
        Some(rest) => rest
            .strip_prefix(':')
            .and_then(|port| port.parse().ok())
            .ok_or_else(invalid)?,
        None => return Err(invalid()),
    };
    if host.is_empty() || port == 0 {
        return Err(invalid());
    }
    Ok(format!("{}:{port}", host.to_ascii_lowercase()))
}

/// Handle to one session. Dropping every clone of its sender ends the session.
pub struct IrisClient {
    commands: UnboundedSender<ClientCommand>,
}

impl IrisClient {
    /// `events` is bounded so that a slow decoder slows the host down instead of filling memory.
    pub fn connect(
        runtime: &Handle,
        options: ConnectOptions,
        events: mpsc::Sender<ClientEvent>,
    ) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        runtime.spawn(async move {
            let reason = match run(options, &events, receiver).await {
                Ok(()) => "Disconnected".into(),
                Err(error) => error.to_string(),
            };
            let _ = events.send(ClientEvent::Disconnected(reason)).await;
        });
        Self { commands }
    }

    /// A client without a connection, and the commands it is given.
    #[cfg(test)]
    pub fn for_test() -> (Self, UnboundedReceiver<ClientCommand>) {
        let (commands, receiver) = mpsc::unbounded_channel();
        (Self { commands }, receiver)
    }

    /// Commands sent before `Connected` or after the end are ignored.
    pub fn send(&self, command: ClientCommand) {
        let _ = self.commands.send(command);
    }

    pub fn sender(&self) -> UnboundedSender<ClientCommand> {
        self.commands.clone()
    }
}

async fn run(
    options: ConnectOptions,
    events: &mpsc::Sender<ClientEvent>,
    mut commands: UnboundedReceiver<ClientCommand>,
) -> Result<(), ClientError> {
    let (sink, stream) = tokio::select! {
        connection = handshake(options, events) => connection?,
        () = cancelled(&mut commands) => return Ok(()),
    };
    let started = Instant::now();
    tokio::select! {
        result = read_loop(stream, events, started) => result,
        result = write_loop(sink, commands, started) => result,
    }
}

async fn cancelled(commands: &mut UnboundedReceiver<ClientCommand>) {
    while !matches!(
        commands.recv().await,
        None | Some(ClientCommand::Disconnect)
    ) {}
}

async fn handshake(
    options: ConnectOptions,
    events: &mpsc::Sender<ClientEvent>,
) -> Result<
    (
        impl Sink<Message, Error = tungstenite::Error> + Unpin,
        impl Stream<Item = Result<Message, tungstenite::Error>> + Unpin,
    ),
    ClientError,
> {
    let verifier = Arc::new(PinnedCert::new(options.pinned_cert));
    let tls = tls_config(verifier.clone()).map_err(|e| tungstenite::Error::Tls(e.into()))?;
    let connect = connect_async_tls_with_config(
        format!("wss://{}/ws", options.address),
        None,
        // Input is many tiny messages, which Nagle's algorithm would hold back.
        true,
        Some(Connector::Rustls(Arc::new(tls))),
    );
    let connection = timeout(STEP_TIMEOUT, connect)
        .await
        .map_err(|_| ClientError::TimedOut)?;
    let seen = *verifier.seen.lock().unwrap_or_else(|e| e.into_inner());
    let (socket, _) = match (connection, options.pinned_cert, seen) {
        (Err(_), Some(pinned), Some(seen)) if pinned != seen => {
            return Err(ClientError::CertificateChanged)
        }
        (connection, ..) => connection?,
    };
    let cert_sha256 = seen.ok_or(ClientError::UnexpectedMessage)?;
    let (mut sink, mut stream) = socket.split();

    let hello = ControlMessage::ClientHello(ClientHello {
        protocol_version: PROTOCOL_VERSION,
        public_key: options.identity.public_key(),
        device_name: options.device_name,
        capabilities: CAPABILITIES,
    });
    sink.send(text(&hello)?).await?;
    let ControlMessage::ServerHello(host) = next_step(&mut stream).await? else {
        return Err(ClientError::UnexpectedMessage);
    };
    if host.protocol_version != PROTOCOL_VERSION {
        return Err(ClientError::ProtocolVersion(host.protocol_version));
    }
    let ControlMessage::AuthChallenge { nonce } = next_step(&mut stream).await? else {
        return Err(ClientError::UnexpectedMessage);
    };
    let signature = options.identity.sign_challenge(&host.public_key, &nonce);
    sink.send(text(&ControlMessage::AuthResponse { signature })?)
        .await?;

    let device_id = DeviceId::from_public_key(&host.public_key);
    let (mut status, mut session_token) = auth_result(next_step(&mut stream).await?)?;
    if status == AuthStatus::PairingRequired {
        sink.send(text(&ControlMessage::PairRequest)?).await?;
        let _ = events
            .send(ClientEvent::AwaitingApproval {
                host_name: host.device_name.clone(),
                host_id: device_id,
            })
            .await;
        // No time limit: a person has to answer, and the user can cancel.
        match next_control(&mut stream).await? {
            ControlMessage::PairDecision { accepted: true } => {}
            ControlMessage::PairDecision { accepted: false } => {
                return Err(ClientError::PairingDeclined)
            }
            _ => return Err(ClientError::UnexpectedMessage),
        }
        (status, session_token) = auth_result(next_step(&mut stream).await?)?;
    }
    if status != AuthStatus::Accepted {
        return Err(ClientError::Rejected);
    }
    let _ = events
        .send(ClientEvent::Connected(ConnectedHost {
            name: host.device_name,
            device_id,
            capabilities: host.capabilities & CAPABILITIES,
            cert_sha256,
            session_token,
        }))
        .await;
    Ok((sink, stream))
}

fn auth_result(message: ControlMessage) -> Result<(AuthStatus, Option<String>), ClientError> {
    match message {
        ControlMessage::AuthResult {
            status,
            session_token,
        } => Ok((status, session_token)),
        _ => Err(ClientError::UnexpectedMessage),
    }
}

async fn next_step<S>(stream: &mut S) -> Result<ControlMessage, ClientError>
where
    S: Stream<Item = Result<Message, tungstenite::Error>> + Unpin,
{
    timeout(STEP_TIMEOUT, next_control(stream))
        .await
        .map_err(|_| ClientError::TimedOut)?
}

async fn next_control<S>(stream: &mut S) -> Result<ControlMessage, ClientError>
where
    S: Stream<Item = Result<Message, tungstenite::Error>> + Unpin,
{
    loop {
        match stream.next().await.ok_or(ClientError::Closed)?? {
            Message::Text(json) => return Ok(serde_json::from_str(&json)?),
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => return Err(ClientError::Closed),
            _ => return Err(ClientError::UnexpectedMessage),
        }
    }
}

fn text(message: &ControlMessage) -> Result<Message, ClientError> {
    Ok(Message::text(serde_json::to_string(message)?))
}

async fn read_loop<S>(
    mut stream: S,
    events: &mpsc::Sender<ClientEvent>,
    started: Instant,
) -> Result<(), ClientError>
where
    S: Stream<Item = Result<Message, tungstenite::Error>> + Unpin,
{
    let mut clipboard_sequence = None;
    loop {
        let message = timeout(SILENCE_LIMIT, stream.next())
            .await
            .map_err(|_| ClientError::TimedOut)?
            .ok_or(ClientError::Closed)??;
        let event = match message {
            Message::Binary(data) => match BinaryFrame::decode(data)? {
                frame @ BinaryFrame::Video { .. } => ClientEvent::VideoFrame(frame),
                BinaryFrame::Audio { data, .. } => ClientEvent::AudioPacket(data),
                _ => continue,
            },
            Message::Text(json) => match serde_json::from_str(&json)? {
                ControlMessage::DisplayList { displays } => ClientEvent::DisplayList(displays),
                ControlMessage::DisplayChanged { display } => ClientEvent::DisplayChanged(display),
                ControlMessage::DesktopStateChanged { state } => {
                    ClientEvent::DesktopStateChanged(state)
                }
                ControlMessage::Pong { client_ts_us, .. } => ClientEvent::Pong {
                    rtt_ms: micros(started).saturating_sub(client_ts_us) as f32 / 1000.0,
                },
                ControlMessage::StreamStats {
                    fps,
                    bitrate_kbps,
                    codec,
                    ..
                } => ClientEvent::StreamStats(StreamStats {
                    fps,
                    bitrate_kbps,
                    codec,
                }),
                ControlMessage::ClipboardUpdate {
                    sequence,
                    content_hash,
                    content,
                } if clipboard_sequence.is_none_or(|last| sequence > last) => {
                    clipboard_sequence = Some(sequence);
                    ClientEvent::ClipboardUpdate(ClipboardUpdate {
                        sequence,
                        content_hash,
                        content,
                    })
                }
                _ => continue,
            },
            Message::Close(_) => return Err(ClientError::Closed),
            _ => continue,
        };
        if events.send(event).await.is_err() {
            return Ok(());
        }
    }
}

async fn write_loop<S>(
    mut sink: S,
    mut commands: UnboundedReceiver<ClientCommand>,
    started: Instant,
) -> Result<(), ClientError>
where
    S: Sink<Message, Error = tungstenite::Error> + Unpin,
{
    let mut pings = interval(PING_INTERVAL);
    loop {
        let message = tokio::select! {
            command = commands.recv() => match command {
                None | Some(ClientCommand::Disconnect) => {
                    // The session is over either way; a dead link must not hold it open.
                    let _ = timeout(PING_INTERVAL, sink.close()).await;
                    return Ok(());
                }
                Some(command) => encode(command)?,
            },
            _ = pings.tick() => text(&ControlMessage::Ping { client_ts_us: micros(started) })?,
        };
        if let Err(error) = sink.send(message).await {
            return match error {
                // The read loop reports why the host closed.
                tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
                    pending().await
                }
                error => Err(error.into()),
            };
        }
    }
}

fn encode(command: ClientCommand) -> Result<Message, ClientError> {
    let binary = |frame: BinaryFrame| {
        let mut buffer = BytesMut::new();
        frame.encode(&mut buffer);
        Ok(Message::Binary(buffer.freeze()))
    };
    let message = match command {
        ClientCommand::SendRawMouse { dx, dy } => {
            return binary(BinaryFrame::MouseRelative { dx, dy })
        }
        ClientCommand::SendRawKey { hid_usage, down } => {
            return binary(BinaryFrame::RawKey { hid_usage, down })
        }
        ClientCommand::SelectDisplay(display_id) => ControlMessage::SelectDisplay { display_id },
        ClientCommand::SetFollowMode(mode) => ControlMessage::SetFollowMode { mode },
        ClientCommand::RequestKeyframe => ControlMessage::RequestKeyframe,
        ClientCommand::SetInputMode(mode) => ControlMessage::SetInputMode { mode },
        ClientCommand::SendInput(event) => ControlMessage::InputEvent { event },
        ClientCommand::SendSas => ControlMessage::SendSas,
        ClientCommand::WakeDisplay => ControlMessage::WakeDisplay,
        ClientCommand::SendClipboard(update) => ControlMessage::ClipboardUpdate {
            sequence: update.sequence,
            content_hash: update.content_hash,
            content: update.content,
        },
        ClientCommand::Disconnect => return Ok(Message::Close(None)),
    };
    text(&message)
}

fn micros(since: Instant) -> u64 {
    since.elapsed().as_micros() as u64
}

#[expect(
    deprecated,
    reason = "iris hosts use ring too; its successor needs a C toolchain"
)]
fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub(crate) fn tls_config(verifier: Arc<PinnedCert>) -> Result<rustls::ClientConfig, rustls::Error> {
    Ok(
        rustls::ClientConfig::builder_with_provider(verifier.provider.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth(),
    )
}

/// Trusts one certificate, or on first use any, and records what the host presented. Names and
/// expiry are not checked: hosts use self-signed certificates and are reached by IP address.
#[derive(Debug)]
pub(crate) struct PinnedCert {
    pinned: Option<[u8; 32]>,
    seen: Mutex<Option<[u8; 32]>>,
    provider: Arc<CryptoProvider>,
}

impl PinnedCert {
    pub fn new(pinned: Option<[u8; 32]>) -> Self {
        Self {
            pinned,
            seen: Mutex::default(),
            provider: ring_provider(),
        }
    }
}

impl ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let hash = content_sha256(end_entity);
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash);
        match self.pinned {
            Some(pinned) if pinned != hash => {
                Err(CertificateError::ApplicationVerificationFailure.into())
            }
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    // These prove that the host holds the certificate's key; without them a pin means nothing.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use iris_proto::auth::verify_challenge;
    use rustls::pki_types::PrivateKeyDer;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{server::TlsStream, TlsAcceptor};
    use tokio_tungstenite::{accept_async, WebSocketStream};

    use super::*;

    type HostSocket = WebSocketStream<TlsStream<TcpStream>>;

    struct TestHost {
        listener: TcpListener,
        acceptor: TlsAcceptor,
        cert_sha256: [u8; 32],
        identity: DeviceIdentity,
    }

    impl TestHost {
        async fn start() -> Self {
            let cert = rcgen::generate_simple_self_signed(["iris".to_owned()]).unwrap();
            let der = cert.cert.der().clone();
            let key = PrivateKeyDer::try_from(cert.key_pair.serialize_der()).unwrap();
            let config = rustls::ServerConfig::builder_with_provider(ring_provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![der.clone()], key)
                .unwrap();
            Self {
                listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
                acceptor: Arc::new(config).into(),
                cert_sha256: content_sha256(&der),
                identity: DeviceIdentity::generate(),
            }
        }

        fn connect(
            &self,
            pinned_cert: Option<[u8; 32]>,
        ) -> (IrisClient, mpsc::Receiver<ClientEvent>) {
            let (sender, events) = mpsc::channel(64);
            let options = ConnectOptions {
                address: self.listener.local_addr().unwrap().to_string(),
                identity: DeviceIdentity::generate(),
                device_name: "laptop".into(),
                pinned_cert,
            };
            let client = IrisClient::connect(&Handle::current(), options, sender);
            (client, events)
        }

        /// Accepts one client and checks its signature.
        async fn authenticate(&self, protocol_version: u32) -> HostSocket {
            let (tcp, _) = self.listener.accept().await.unwrap();
            let mut socket = accept_async(self.acceptor.accept(tcp).await.unwrap())
                .await
                .unwrap();
            let ControlMessage::ClientHello(client) = next_control(&mut socket).await.unwrap()
            else {
                panic!("expected client_hello")
            };
            say(
                &mut socket,
                ControlMessage::ServerHello(ServerHello {
                    protocol_version,
                    public_key: self.identity.public_key(),
                    device_name: "desk".into(),
                    capabilities: Capabilities::CLIPBOARD | Capabilities::HW_ENCODE,
                }),
            )
            .await;
            if protocol_version != PROTOCOL_VERSION {
                return socket;
            }
            let nonce = [5; 32];
            say(&mut socket, ControlMessage::AuthChallenge { nonce }).await;
            let ControlMessage::AuthResponse { signature } =
                next_control(&mut socket).await.unwrap()
            else {
                panic!("expected auth_response")
            };
            let host_key = self.identity.public_key();
            verify_challenge(&client.public_key, &host_key, &nonce, &signature).unwrap();
            socket
        }
    }

    async fn say(socket: &mut HostSocket, message: ControlMessage) {
        socket.send(text(&message).unwrap()).await.unwrap();
    }

    /// Next message that is not a keepalive ping.
    async fn heard(socket: &mut HostSocket) -> Message {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let ping = matches!(&message, Message::Text(json) if json.contains("\"ping\""));
            if !ping {
                return message;
            }
        }
    }

    fn accepted() -> ControlMessage {
        ControlMessage::AuthResult {
            status: AuthStatus::Accepted,
            session_token: Some("t0k".into()),
        }
    }

    #[tokio::test]
    async fn pairs_then_exchanges_messages() {
        let host = TestHost::start().await;
        let (client, mut events) = host.connect(None);
        let mut socket = host.authenticate(PROTOCOL_VERSION).await;
        say(
            &mut socket,
            ControlMessage::AuthResult {
                status: AuthStatus::PairingRequired,
                session_token: None,
            },
        )
        .await;
        let request = next_control(&mut socket).await.unwrap();
        assert_eq!(request, ControlMessage::PairRequest);
        assert_eq!(
            events.recv().await,
            Some(ClientEvent::AwaitingApproval {
                host_name: "desk".into(),
                host_id: host.identity.device_id(),
            })
        );
        say(&mut socket, ControlMessage::PairDecision { accepted: true }).await;
        say(&mut socket, accepted()).await;
        assert_eq!(
            events.recv().await,
            Some(ClientEvent::Connected(ConnectedHost {
                name: "desk".into(),
                device_id: host.identity.device_id(),
                capabilities: Capabilities::CLIPBOARD,
                cert_sha256: host.cert_sha256,
                session_token: Some("t0k".into()),
            }))
        );

        let ControlMessage::Ping { client_ts_us } = next_control(&mut socket).await.unwrap() else {
            panic!("expected ping")
        };
        say(
            &mut socket,
            ControlMessage::Pong {
                client_ts_us,
                server_ts_us: 0,
            },
        )
        .await;
        assert!(matches!(
            events.recv().await,
            Some(ClientEvent::Pong { rtt_ms }) if rtt_ms < 5000.0
        ));

        let video = BinaryFrame::Video {
            keyframe: true,
            timestamp_us: 1,
            display_gen: 3,
            data: bytes::Bytes::from_static(&[1, 2]),
        };
        let packet = Bytes::from_static(&[7, 8]);
        let audio = BinaryFrame::Audio {
            timestamp_us: 1,
            data: packet.clone(),
        };
        for frame in [&video, &audio] {
            let mut encoded = BytesMut::new();
            frame.encode(&mut encoded);
            let message = Message::Binary(encoded.freeze());
            socket.send(message).await.unwrap();
        }
        assert_eq!(events.recv().await, Some(ClientEvent::VideoFrame(video)));
        assert_eq!(events.recv().await, Some(ClientEvent::AudioPacket(packet)));

        // The repeated sequence number is stale.
        for (sequence, content) in [(4, "new"), (4, "stale"), (5, "newer")] {
            say(
                &mut socket,
                ControlMessage::ClipboardUpdate {
                    sequence,
                    content_hash: [0; 32],
                    content: ClipboardContent::Text(content.into()),
                },
            )
            .await;
        }
        for (sequence, expected) in [(4, "new"), (5, "newer")] {
            let update = ClipboardUpdate {
                sequence,
                content_hash: [0; 32],
                content: ClipboardContent::Text(expected.into()),
            };
            assert_eq!(
                events.recv().await,
                Some(ClientEvent::ClipboardUpdate(update))
            );
        }

        client.send(ClientCommand::SendRawMouse { dx: -3, dy: 4 });
        let Message::Binary(frame) = heard(&mut socket).await else {
            panic!("expected a binary frame")
        };
        assert_eq!(
            BinaryFrame::decode(frame).unwrap(),
            BinaryFrame::MouseRelative { dx: -3, dy: 4 }
        );
        client.send(ClientCommand::SendSas);
        assert_eq!(
            heard(&mut socket).await,
            text(&ControlMessage::SendSas).unwrap()
        );
        client.send(ClientCommand::WakeDisplay);
        assert_eq!(
            heard(&mut socket).await,
            text(&ControlMessage::WakeDisplay).unwrap()
        );
        client.send(ClientCommand::Disconnect);
        assert!(matches!(heard(&mut socket).await, Message::Close(_)));
        let end = ClientEvent::Disconnected("Disconnected".into());
        assert_eq!(events.recv().await, Some(end));
    }

    #[tokio::test]
    async fn pinned_certificate_must_match() {
        let host = TestHost::start().await;
        let (_client, mut events) = host.connect(Some(host.cert_sha256));
        let mut socket = host.authenticate(PROTOCOL_VERSION).await;
        say(&mut socket, accepted()).await;
        assert!(matches!(
            events.recv().await,
            Some(ClientEvent::Connected(_))
        ));

        let (_client, mut events) = host.connect(Some([0; 32]));
        let (tcp, _) = host.listener.accept().await.unwrap();
        assert!(host.acceptor.accept(tcp).await.is_err());
        let reason = ClientError::CertificateChanged.to_string();
        assert_eq!(events.recv().await, Some(ClientEvent::Disconnected(reason)));
    }

    #[tokio::test]
    async fn refusals_end_the_session() {
        let host = TestHost::start().await;
        let (_client, mut events) = host.connect(None);
        let mut socket = host.authenticate(PROTOCOL_VERSION).await;
        let rejected = ControlMessage::AuthResult {
            status: AuthStatus::Rejected,
            session_token: None,
        };
        say(&mut socket, rejected).await;
        let reason = ClientError::Rejected.to_string();
        assert_eq!(events.recv().await, Some(ClientEvent::Disconnected(reason)));

        let (_client, mut events) = host.connect(None);
        let _socket = host.authenticate(PROTOCOL_VERSION + 1).await;
        let reason = ClientError::ProtocolVersion(PROTOCOL_VERSION + 1).to_string();
        assert_eq!(events.recv().await, Some(ClientEvent::Disconnected(reason)));
    }

    #[tokio::test]
    async fn dropping_the_client_cancels_the_handshake() {
        let host = TestHost::start().await;
        let (client, mut events) = host.connect(None);
        let _socket = host.authenticate(PROTOCOL_VERSION).await;
        drop(client);
        let end = ClientEvent::Disconnected("Disconnected".into());
        assert_eq!(events.recv().await, Some(end));
    }

    #[test]
    fn addresses_are_normalized() {
        for (input, expected) in [
            (" 192.168.1.50 ", "192.168.1.50:7890"),
            ("192.168.1.50:9000", "192.168.1.50:9000"),
            ("Desk.tail1234.ts.net", "desk.tail1234.ts.net:7890"),
            ("fd7a::1", "[fd7a::1]:7890"),
            ("[fd7a::1]:9000", "[fd7a::1]:9000"),
        ] {
            assert_eq!(normalize_address(input).unwrap(), expected);
        }
        for input in [
            "",
            "a b",
            "host:",
            "host:0",
            "host:99999",
            "u@host",
            "a/b",
            "wss://a",
        ] {
            assert!(normalize_address(input).is_err(), "{input:?}");
        }
    }
}
