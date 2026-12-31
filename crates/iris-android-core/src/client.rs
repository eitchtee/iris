//! Network client: TLS with certificates pinned on first use, the Iris handshake, and the
//! message loop.
//!
//! shortcut: a copy of `iris-app/src/client.rs`, so fixes have to go into both. Move them into a crate
//! that both apps use once the desktop app can take the change.

use std::future::pending;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use futures_util::stream::FuturesUnordered;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use iris_proto::auth::{content_sha256, DeviceId, DeviceIdentity};
use iris_proto::frame::{BinaryFrame, GamepadState};
use iris_proto::hid::HidUsage;
use iris_proto::protocol::*;
use iris_proto::ProtoError;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use serde::Deserialize;
use thiserror::Error;
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio::time::{interval, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::{self, http::uri::Authority, Message};
use tokio_tungstenite::{client_async_tls_with_config, Connector, MaybeTlsStream, WebSocketStream};

use crate::clipboard::ClipboardUpdate;
use crate::gamepad::Gamepads;
use crate::quic::{self, QuicLink};

const DEFAULT_PORT: u16 = 7890;

pub(crate) const STEP_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// For an address without a pinned certificate while there are others left to try.
const FAILOVER_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long an address is tried alone before the next one joins.
const HEAD_START: Duration = Duration::from_millis(250);
/// More than any host needs, so that none fills the list of saved addresses.
const MAX_ADVERTISED: usize = 16;
/// A dead link accepts no more data, and the system would retry for minutes before saying so.
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const FIRST_RETRY: Duration = Duration::from_millis(500);
const MAX_RETRY: Duration = Duration::from_secs(5);
pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(1);
/// The host answers every ping, so this much silence means the link is gone.
pub(crate) const SILENCE_LIMIT: Duration = Duration::from_secs(4);

/// Besides [`Capabilities::HEVC`], which depends on the device.
const CAPABILITIES: Capabilities = Capabilities(
    Capabilities::GAME_MODE.0
        | Capabilities::MULTI_MONITOR.0
        | Capabilities::AUTO_FOLLOW.0
        | Capabilities::CLIPBOARD.0
        | Capabilities::FILE_TRANSFER.0
        | Capabilities::REMOTE_UNLOCK_SAS.0
        | Capabilities::HW_ENCODE.0
        | Capabilities::AUTO_GAME_MODE.0
        | Capabilities::AUDIO.0
        | Capabilities::HOST_AUDIO_MUTE.0
        | Capabilities::HOST_CURSOR.0
        | Capabilities::CURSOR_SHAPE.0
        | Capabilities::QUIC_MEDIA.0
        | Capabilities::STREAM_QUALITY.0
        | Capabilities::KEEP_AWAKE.0
        | Capabilities::GAMEPAD.0
        | Capabilities::TARGET_FPS.0
        | Capabilities::HOST_ACTIONS.0
        | Capabilities::PRIVACY_SCREEN.0
        | Capabilities::MATCH_RESOLUTION.0
        | Capabilities::MIC.0
        | Capabilities::MIC_VIRTUAL_DEVICE.0
        | Capabilities::BITRATE_LIMIT.0,
);

/// How the user wants video and sound to travel from a host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaTransportPref {
    /// QUIC where it works.
    #[default]
    Auto,
    /// The same, but the user hears of it where it doesn't.
    Quic,
    Tcp,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamStats {
    pub fps: f32,
    pub bitrate_kbps: u32,
    /// What the host takes to encode a picture, on average.
    pub encode_ms: f32,
    pub codec: VideoCodec,
}

#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// From [`normalize_address`]. Tried in this order until the host answers. More than one needs
    /// `pinned_cert` to tell the host from others.
    pub addresses: Vec<String>,
    pub identity: DeviceIdentity,
    pub device_name: String,
    /// Certificate trusted earlier. `None` trusts whichever one the host presents.
    pub pinned_cert: Option<[u8; 32]>,
    /// Until [`ClientCommand::SetMediaTransport`] changes it.
    pub media_transport: MediaTransportPref,
    /// Whether this device can decode HEVC.
    pub hevc: bool,
    /// Asks for the host's cameras and microphone, and nothing else.
    pub camera_monitor: bool,
    /// Only sends input, and gets nothing of the host's screen.
    pub remote_control: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedHost {
    pub name: String,
    /// The one of [`ConnectOptions::addresses`] that led to the host.
    pub address: String,
    /// Where else the host says it can be reached, normalized.
    pub advertised_addresses: Vec<String>,
    /// What wakes the host over Wake-on-LAN.
    pub mac_addresses: Vec<String>,
    pub device_id: DeviceId,
    /// Features both peers support.
    pub capabilities: Capabilities,
    pub cert_sha256: [u8; 32],
    /// Lets file requests in until this connection ends.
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
    /// A format byte and the sound in that format.
    AudioPacket {
        timestamp_us: u64,
        data: Bytes,
    },
    /// How fast the motors of a gamepad run from now on.
    GamepadRumble {
        index: u8,
        /// The heavy motor.
        low_freq: u16,
        /// The light motor.
        high_freq: u16,
    },
    /// What a camera monitor can watch. Comes with every connection, and is followed by nothing until
    /// [`ClientCommand::SetCameraMonitor`].
    Cameras(Vec<CameraInfo>),
    CameraFrame {
        /// The place of the camera in [`ClientEvent::Cameras`].
        index: u8,
        jpeg: Bytes,
    },
    /// As [`ClientCommand::SendMic`].
    HostMic(Bytes),
    Pong {
        rtt_ms: f32,
    },
    StreamStats(StreamStats),
    ClipboardUpdate(ClipboardUpdate),
    DesktopStateChanged(DesktopState),
    /// Whether a game on the host has taken the mouse for itself.
    MouseGrabChanged(bool),
    /// Someone at the host has turned the privacy screen off.
    PrivacyScreenEnded,
    /// What the host's cursor looks like now.
    CursorShape(CursorShape),
    /// What carries the media from now on. A connection starts with TCP. TCP again without the user
    /// having chosen it means that QUIC doesn't work.
    MediaTransport(MediaTransport),
    /// The link was lost. `Connected` follows once a retry succeeds.
    Reconnecting {
        /// Counts from 1 for each loss.
        attempt: u32,
        reason: String,
    },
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
    SendRawMouse {
        dx: i32,
        dy: i32,
    },
    SendRawKey {
        hid_usage: HidUsage,
        down: bool,
    },
    /// Repeated as needed. Not sent to hosts without [`Capabilities::GAMEPAD`].
    SendGamepad {
        index: u8,
        state: GamepadState,
    },
    /// 48 kHz mono `i16` samples, little-endian, 20 ms at a time. Not sent to hosts without
    /// [`Capabilities::MIC`].
    SendMic(Bytes),
    SendSas,
    WakeDisplay,
    /// Whether the host silences its own speakers.
    SetHostAudioMute(bool),
    /// Whether the video includes the host's own cursor.
    SetShowHostCursor(bool),
    /// Not sent to hosts without [`Capabilities::HEVC`].
    SetVideoCodec(VideoCodec),
    /// Applies at once. Hosts without [`Capabilities::QUIC_MEDIA`] stay with TCP.
    SetMediaTransport(MediaTransportPref),
    /// Not sent to hosts without [`Capabilities::STREAM_QUALITY`].
    SetStreamQuality(StreamQuality),
    /// Whether the host keeps its displays on. Not sent to hosts without
    /// [`Capabilities::KEEP_AWAKE`].
    SetKeepHostAwake(bool),
    /// Not sent to hosts without [`Capabilities::TARGET_FPS`].
    SetTargetFps(u32),
    /// In megabits a second. Not sent to hosts without [`Capabilities::BITRATE_LIMIT`].
    SetBitrateLimit(u32),
    /// The pixels there are for the video, which the host's display is to match, or 0 and 0 for its
    /// own resolution. Not sent to hosts without [`Capabilities::MATCH_RESOLUTION`].
    SetPreferredResolution {
        width: u32,
        height: u32,
    },
    /// Not sent to hosts without [`Capabilities::HOST_ACTIONS`].
    HostAction(HostAction),
    /// Whether the host blacks out its own displays. Not sent to hosts without
    /// [`Capabilities::PRIVACY_SCREEN`].
    SetPrivacyScreen(bool),
    SendClipboard(ClipboardUpdate),
    /// All that a camera monitor gets from now on.
    SetCameraMonitor {
        camera_ids: Vec<String>,
        listen_mic: bool,
    },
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
    #[error("The host ended the session")]
    EndedByHost,
    #[error(
        "This host's certificate changed since you last connected. If you expected that, \
         remove the saved device and connect again"
    )]
    CertificateChanged,
    #[error("The host speaks protocol version {0}, this app speaks {PROTOCOL_VERSION}")]
    ProtocolVersion(u32),
    #[error("The host rejected this device")]
    Rejected,
    /// In the host's words.
    #[error("{0}")]
    Refused(String),
    #[error(
        "Camera & microphone monitoring is disabled on this host, or its Iris is too old for it"
    )]
    NoCameraMonitor,
    #[error("Iris on this host is too old for the remote. Update it there")]
    NoRemoteControl,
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

impl ClientError {
    /// Whether the network is to blame, so that trying again can help.
    fn is_link_loss(&self) -> bool {
        matches!(self, Self::TimedOut | Self::Closed | Self::WebSocket(_))
    }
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

/// Handle to one session. Dropping it ends the session.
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

    /// Commands sent before `Connected` or after the end are ignored. While reconnecting, only
    /// the choice of display, follow mode, input mode, muted host speakers, host cursor, codec,
    /// quality, transport and whether the host stays awake is kept.
    pub fn send(&self, command: ClientCommand) {
        let _ = self.commands.send(command);
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// What the user chose last. The host forgets it with the connection.
#[derive(Default)]
struct Choices {
    display_id: Option<String>,
    follow_mode: Option<FollowMode>,
    input_mode: Option<InputMode>,
    host_audio_muted: Option<bool>,
    show_host_cursor: Option<bool>,
    video_codec: Option<VideoCodec>,
    stream_quality: Option<StreamQuality>,
    keep_host_awake: Option<bool>,
    target_fps: Option<u32>,
    bitrate_limit: Option<u32>,
    preferred_resolution: Option<(u32, u32)>,
    privacy_screen: Option<bool>,
    /// Followed by [`quic::run`].
    media_transport: watch::Sender<MediaTransportPref>,
}

impl Choices {
    fn remember(&mut self, command: &ClientCommand) {
        match command {
            ClientCommand::SelectDisplay(id) => self.display_id = Some(id.clone()),
            ClientCommand::SetFollowMode(mode) => self.follow_mode = Some(*mode),
            ClientCommand::SetInputMode(mode) => self.input_mode = Some(*mode),
            ClientCommand::SetHostAudioMute(muted) => self.host_audio_muted = Some(*muted),
            ClientCommand::SetShowHostCursor(show) => self.show_host_cursor = Some(*show),
            ClientCommand::SetVideoCodec(codec) => self.video_codec = Some(*codec),
            ClientCommand::SetStreamQuality(quality) => self.stream_quality = Some(*quality),
            ClientCommand::SetKeepHostAwake(on) => self.keep_host_awake = Some(*on),
            ClientCommand::SetTargetFps(fps) => self.target_fps = Some(*fps),
            ClientCommand::SetBitrateLimit(mbps) => self.bitrate_limit = Some(*mbps),
            ClientCommand::SetPreferredResolution { width, height } => {
                self.preferred_resolution = Some((*width, *height));
            }
            ClientCommand::SetPrivacyScreen(on) => self.privacy_screen = Some(*on),
            ClientCommand::SetMediaTransport(pref) => {
                self.media_transport.send_replace(*pref);
            }
            _ => {}
        }
    }

    fn commands(&self) -> impl Iterator<Item = ClientCommand> {
        let display = self.display_id.clone().map(ClientCommand::SelectDisplay);
        let follow = self.follow_mode.map(ClientCommand::SetFollowMode);
        let input = self.input_mode.map(ClientCommand::SetInputMode);
        let mute = self.host_audio_muted.map(ClientCommand::SetHostAudioMute);
        let cursor = self.show_host_cursor.map(ClientCommand::SetShowHostCursor);
        let codec = self.video_codec.map(ClientCommand::SetVideoCodec);
        let quality = self.stream_quality.map(ClientCommand::SetStreamQuality);
        let awake = self.keep_host_awake.map(ClientCommand::SetKeepHostAwake);
        let fps = self.target_fps.map(ClientCommand::SetTargetFps);
        let limit = self.bitrate_limit.map(ClientCommand::SetBitrateLimit);
        let resolution = self.preferred_resolution;
        let resolution = resolution
            .map(|(width, height)| ClientCommand::SetPreferredResolution { width, height });
        let privacy = self.privacy_screen.map(ClientCommand::SetPrivacyScreen);
        display
            .into_iter()
            .chain(follow)
            .chain(input)
            .chain(mute)
            .chain(cursor)
            .chain(codec)
            .chain(quality)
            .chain(awake)
            .chain(fps)
            .chain(limit)
            .chain(resolution)
            .chain(privacy)
    }
}

async fn run(
    mut options: ConnectOptions,
    events: &mpsc::Sender<ClientEvent>,
    mut commands: UnboundedReceiver<ClientCommand>,
) -> Result<(), ClientError> {
    let mut ignored = Choices::default();
    let (mut socket, mut host, mut link) = tokio::select! {
        connection = handshake(&mut options, events, false) => {
            let (socket, host, cert_sha256, link) = connection?;
            // Whatever answers after a loss must be this same host.
            options.pinned_cert = Some(cert_sha256);
            (socket, host, link)
        }
        () = cancelled(&mut commands, &mut ignored) => return Ok(()),
    };
    let mut choices = Choices {
        media_transport: watch::Sender::new(options.media_transport),
        ..Default::default()
    };
    loop {
        let started = Instant::now();
        let (sink, stream) = socket.split();
        let newest = Newest::default();
        let active = watch::Sender::new(None);
        let transport = choices.media_transport.subscribe();
        let result = tokio::select! {
            // First, because it knows whether the host ended the session on purpose.
            biased;
            result = read_loop(stream, events, &newest, started) => result,
            result = write_loop(sink, host, &mut commands, &mut choices, &active, started) => {
                result
            }
            () = quic::run(link, transport, &active, &newest, events) => unreachable!(),
        };
        let Err(mut error) = result else {
            return Ok(());
        };
        let mut attempt = 0;
        (socket, host, link) = loop {
            if !error.is_link_loss() {
                return Err(error);
            }
            attempt += 1;
            let reason = error.to_string();
            let retry = async {
                let _ = events
                    .send(ClientEvent::Reconnecting { attempt, reason })
                    .await;
                sleep(retry_delay(attempt)).await;
                handshake(&mut options, events, true).await
            };
            tokio::select! {
                connection = retry => match connection {
                    Ok((socket, host, _, link)) => break (socket, host, link),
                    Err(failure) => error = failure,
                },
                () = cancelled(&mut commands, &mut choices) => return Ok(()),
                () = events.closed() => return Ok(()),
            }
        };
    }
}

fn retry_delay(attempt: u32) -> Duration {
    let doublings = attempt.saturating_sub(1).min(4);
    (FIRST_RETRY * (1 << doublings)).min(MAX_RETRY)
}

/// Drops commands until the user ends the session: input typed at a frozen picture must not reach
/// the host later.
async fn cancelled(commands: &mut UnboundedReceiver<ClientCommand>, choices: &mut Choices) {
    loop {
        match commands.recv().await {
            None | Some(ClientCommand::Disconnect) => return,
            Some(command) => choices.remember(&command),
        }
    }
}

/// Connects to the address where the host answers first, and returns the hash of its certificate.
/// Moves that address to the front, where the next attempt starts.
async fn open_any(
    options: &mut ConnectOptions,
    reconnecting: bool,
) -> Result<(Socket, [u8; 32]), ClientError> {
    let pinned_cert = options.pinned_cert;
    let last = options.addresses.len().saturating_sub(1);
    let mut waiting = options
        .addresses
        .iter()
        .enumerate()
        .map(|(index, address)| {
            let limit = if pinned_cert.is_some() || index == last {
                CONNECT_TIMEOUT
            } else {
                FAILOVER_TIMEOUT
            };
            async move { (index, open(address, pinned_cert, limit).await) }
        });
    let mut attempts = FuturesUnordered::from_iter(waiting.next());
    let mut failure = None;
    let (index, connection) = loop {
        let result = tokio::select! {
            result = attempts.next() => result,
            // Without a pin, whichever answers is trusted, so the better address gets its full time.
            () = sleep(HEAD_START), if pinned_cert.is_some() && waiting.len() > 0 => {
                attempts.extend(waiting.next());
                continue;
            }
        };
        match result {
            Some((index, Ok(connection))) => break (index, connection),
            Some((_, Err(error))) => {
                // The user has to hear of a changed certificate. But a session that was running can
                // wait for the host to come back while another machine has one of its addresses.
                if failure.is_none() || error.is_link_loss() == reconnecting {
                    failure = Some(error);
                }
                attempts.extend(waiting.next());
            }
            None => return Err(failure.unwrap_or(ClientError::InvalidAddress)),
        }
    };
    // Gives up on the others.
    drop(attempts);
    options.addresses[..=index].rotate_right(1);
    Ok(connection)
}

async fn open(
    address: &str,
    pinned_cert: Option<[u8; 32]>,
    tcp_limit: Duration,
) -> Result<(Socket, [u8; 32]), ClientError> {
    let verifier = Arc::new(PinnedCert::new(pinned_cert));
    let tls = tls_config(verifier.clone()).map_err(|e| tungstenite::Error::Tls(e.into()))?;
    let tcp = timeout(tcp_limit, TcpStream::connect(address))
        .await
        .map_err(|_| ClientError::TimedOut)?
        .map_err(tungstenite::Error::Io)?;
    // Input is many tiny messages, which Nagle's algorithm would hold back.
    tcp.set_nodelay(true).map_err(tungstenite::Error::Io)?;
    let connect = client_async_tls_with_config(
        format!("wss://{address}/ws"),
        tcp,
        None,
        Some(Connector::Rustls(Arc::new(tls))),
    );
    let connection = timeout(CONNECT_TIMEOUT, connect)
        .await
        .map_err(|_| ClientError::TimedOut)?;
    let seen = *verifier.seen.lock().unwrap_or_else(|e| e.into_inner());
    let (socket, _) = match (connection, pinned_cert, seen) {
        (Err(_), Some(pinned), Some(seen)) if pinned != seen => {
            return Err(ClientError::CertificateChanged)
        }
        (connection, ..) => connection?,
    };
    Ok((socket, seen.ok_or(ClientError::UnexpectedMessage)?))
}

/// Returns the authenticated connection, what the host supports, the hash of its certificate, and
/// where to attach QUIC if the host takes it.
async fn handshake(
    options: &mut ConnectOptions,
    events: &mpsc::Sender<ClientEvent>,
    reconnecting: bool,
) -> Result<(Socket, Capabilities, [u8; 32], Option<QuicLink>), ClientError> {
    let (mut socket, cert_sha256) = open_any(options, reconnecting).await?;

    let capabilities = if options.camera_monitor {
        // Alone, because it tells the host what this connection is for.
        Capabilities::CAMERA_MONITOR
    } else if options.remote_control {
        // Alone too, for the same reason.
        Capabilities::REMOTE_CONTROL
    } else if options.hevc {
        CAPABILITIES | Capabilities::HEVC
    } else {
        CAPABILITIES
    };
    let hello = ControlMessage::ClientHello(ClientHello {
        protocol_version: PROTOCOL_VERSION,
        public_key: options.identity.public_key(),
        device_name: options.device_name.clone(),
        capabilities,
    });
    send(&mut socket, text(&hello)?).await?;
    let ControlMessage::ServerHello(host) = next_step(&mut socket).await? else {
        return Err(ClientError::UnexpectedMessage);
    };
    if host.protocol_version != PROTOCOL_VERSION {
        return Err(ClientError::ProtocolVersion(host.protocol_version));
    }
    if options.camera_monitor && !host.capabilities.contains(Capabilities::CAMERA_MONITOR) {
        return Err(ClientError::NoCameraMonitor);
    }
    // Older hosts would start to stream.
    if options.remote_control && !host.capabilities.contains(Capabilities::REMOTE_CONTROL) {
        return Err(ClientError::NoRemoteControl);
    }
    let ControlMessage::AuthChallenge { nonce } = next_step(&mut socket).await? else {
        return Err(ClientError::UnexpectedMessage);
    };
    let signature = options.identity.sign_challenge(&host.public_key, &nonce);
    let response = ControlMessage::AuthResponse { signature };
    send(&mut socket, text(&response)?).await?;

    let device_id = DeviceId::from_public_key(&host.public_key);
    let (mut status, mut session_token) = auth_result(next_step(&mut socket).await?)?;
    if status == AuthStatus::PairingRequired {
        if reconnecting {
            // The host's user removed this device, and must not be asked again unprompted.
            return Err(ClientError::Rejected);
        }
        send(&mut socket, text(&ControlMessage::PairRequest)?).await?;
        let _ = events
            .send(ClientEvent::AwaitingApproval {
                host_name: host.device_name.clone(),
                host_id: device_id,
            })
            .await;
        // No time limit: a person has to answer, and the user can cancel.
        match next_control(&mut socket).await? {
            ControlMessage::PairDecision { accepted: true } => {}
            ControlMessage::PairDecision { accepted: false } => {
                // Perhaps nobody declined.
                let verdict = next_step(&mut socket).await.and_then(auth_result);
                return Err(match verdict {
                    Err(refused @ ClientError::Refused(_)) => refused,
                    _ => ClientError::PairingDeclined,
                });
            }
            _ => return Err(ClientError::UnexpectedMessage),
        }
        (status, session_token) = auth_result(next_step(&mut socket).await?)?;
    }
    if status != AuthStatus::Accepted {
        return Err(ClientError::Rejected);
    }
    if options.camera_monitor {
        send(&mut socket, text(&ControlMessage::StartCameraMonitor)?).await?;
    }
    let link = QuicLink::new(
        peer_address(&socket).filter(|_| host.capabilities.contains(Capabilities::QUIC_MEDIA)),
        cert_sha256,
        session_token.as_deref(),
    );
    let address = options.addresses[0].clone();
    // One that is malformed would spoil the saved device.
    let advertised = host.addresses.iter().take(MAX_ADVERTISED);
    let advertised_addresses: Vec<_> = advertised
        .filter_map(|address| normalize_address(address).ok())
        .collect();
    // For when this device changes networks during the session.
    for address in &advertised_addresses {
        if !options.addresses.contains(address) {
            options.addresses.push(address.clone());
        }
    }
    let mac_addresses = host
        .mac_addresses
        .into_iter()
        .take(MAX_ADVERTISED)
        .collect();
    let _ = events
        .send(ClientEvent::Connected(ConnectedHost {
            name: host.device_name,
            address,
            advertised_addresses,
            mac_addresses,
            device_id,
            capabilities: host.capabilities & capabilities,
            cert_sha256,
            session_token,
        }))
        .await;
    Ok((socket, host.capabilities, cert_sha256, link))
}

/// Where the name of the host led, so that QUIC reaches the same machine.
fn peer_address(socket: &Socket) -> Option<SocketAddr> {
    match socket.get_ref() {
        MaybeTlsStream::Rustls(tls) => tls.get_ref().0.peer_addr().ok(),
        _ => None,
    }
}

/// The highest `display_gen` that has arrived on either transport.
#[derive(Default)]
pub(crate) struct Newest(AtomicU32);

impl Newest {
    /// Whether to show this video frame. Every switch of the transport starts a generation, so what
    /// the transport before still delivers is older.
    pub fn admits(&self, frame: &BinaryFrame) -> bool {
        let BinaryFrame::Video { display_gen, .. } = frame else {
            return true;
        };
        self.0.fetch_max(*display_gen, Ordering::Relaxed) <= *display_gen
    }
}

fn auth_result(message: ControlMessage) -> Result<(AuthStatus, Option<String>), ClientError> {
    match message {
        ControlMessage::AuthResult {
            reason: Some(reason),
            ..
        } => Err(ClientError::Refused(reason)),
        ControlMessage::AuthResult {
            status,
            session_token,
            ..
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

async fn send<S>(sink: &mut S, message: Message) -> Result<(), ClientError>
where
    S: Sink<Message, Error = tungstenite::Error> + Unpin,
{
    // A large clipboard gets another second per megabyte, so a slow link is not taken for dead.
    let limit = WRITE_TIMEOUT + Duration::from_micros(message.len() as u64);
    timeout(limit, sink.send(message))
        .await
        .map_err(|_| ClientError::TimedOut)??;
    Ok(())
}

async fn read_loop<S>(
    mut stream: S,
    events: &mpsc::Sender<ClientEvent>,
    newest: &Newest,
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
                frame if !newest.admits(&frame) => continue,
                frame @ BinaryFrame::Video { .. } => ClientEvent::VideoFrame(frame),
                BinaryFrame::CameraFrame { index, jpeg } => {
                    ClientEvent::CameraFrame { index, jpeg }
                }
                BinaryFrame::HostMic { data } => ClientEvent::HostMic(data),
                BinaryFrame::Audio { timestamp_us, data } => {
                    ClientEvent::AudioPacket { timestamp_us, data }
                }
                BinaryFrame::GamepadRumble {
                    index,
                    low_freq,
                    high_freq,
                } => ClientEvent::GamepadRumble {
                    index,
                    low_freq,
                    high_freq,
                },
                _ => continue,
            },
            Message::Text(json) => match serde_json::from_str(&json)? {
                ControlMessage::DisplayList { displays } => ClientEvent::DisplayList(displays),
                ControlMessage::DisplayChanged { display } => ClientEvent::DisplayChanged(display),
                ControlMessage::DesktopStateChanged { state } => {
                    ClientEvent::DesktopStateChanged(state)
                }
                ControlMessage::MouseGrabChanged { grabbed } => {
                    ClientEvent::MouseGrabChanged(grabbed)
                }
                ControlMessage::SetPrivacyScreen { enabled: false } => {
                    ClientEvent::PrivacyScreenEnded
                }
                ControlMessage::Cameras { cameras } => ClientEvent::Cameras(cameras),
                ControlMessage::Error { message } => return Err(ClientError::Refused(message)),
                ControlMessage::CursorShape { shape } => ClientEvent::CursorShape(shape),
                ControlMessage::Pong { client_ts_us, .. } => ClientEvent::Pong {
                    rtt_ms: micros(started).saturating_sub(client_ts_us) as f32 / 1000.0,
                },
                ControlMessage::StreamStats {
                    fps,
                    bitrate_kbps,
                    encode_ms,
                    codec,
                } => ClientEvent::StreamStats(StreamStats {
                    fps,
                    bitrate_kbps,
                    encode_ms,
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
            Message::Close(_) => return Err(ClientError::EndedByHost),
            _ => continue,
        };
        if events.send(event).await.is_err() {
            return Ok(());
        }
    }
}

/// Hosts hang up at messages they don't know.
fn understands(host: Capabilities, command: &ClientCommand) -> bool {
    match command {
        ClientCommand::SetVideoCodec(_) => host.contains(Capabilities::HEVC),
        ClientCommand::SetMediaTransport(_) => host.contains(Capabilities::QUIC_MEDIA),
        ClientCommand::SetStreamQuality(_) => host.contains(Capabilities::STREAM_QUALITY),
        ClientCommand::SetKeepHostAwake(_) => host.contains(Capabilities::KEEP_AWAKE),
        ClientCommand::SetTargetFps(_) => host.contains(Capabilities::TARGET_FPS),
        ClientCommand::SetBitrateLimit(_) => host.contains(Capabilities::BITRATE_LIMIT),
        ClientCommand::SetPreferredResolution { .. } => {
            host.contains(Capabilities::MATCH_RESOLUTION)
        }
        ClientCommand::HostAction(_) => host.contains(Capabilities::HOST_ACTIONS),
        ClientCommand::SetPrivacyScreen(_) => host.contains(Capabilities::PRIVACY_SCREEN),
        ClientCommand::SendGamepad { .. } => host.contains(Capabilities::GAMEPAD),
        ClientCommand::SendMic(_) => host.contains(Capabilities::MIC),
        _ => true,
    }
}

async fn write_loop<S>(
    mut sink: S,
    host: Capabilities,
    commands: &mut UnboundedReceiver<ClientCommand>,
    choices: &mut Choices,
    quic: &watch::Sender<Option<quinn::Connection>>,
    started: Instant,
) -> Result<(), ClientError>
where
    S: Sink<Message, Error = tungstenite::Error> + Unpin,
{
    for command in choices.commands().filter(|c| understands(host, c)) {
        send(&mut sink, encode(command)?).await?;
    }
    let mut pings = interval(PING_INTERVAL);
    let mut gamepads = Gamepads::default();
    loop {
        let repeat = async {
            match gamepads.next_repeat() {
                Some((due, command)) => {
                    sleep_until(due.into()).await;
                    command
                }
                None => pending().await,
            }
        };
        let command = tokio::select! {
            command = commands.recv() => match command {
                None | Some(ClientCommand::Disconnect) => {
                    // The session is over either way; a dead link must not hold it open.
                    let _ = timeout(PING_INTERVAL, sink.close()).await;
                    return Ok(());
                }
                command => command,
            },
            command = repeat => Some(command),
            _ = pings.tick() => None,
        };
        let message = if let Some(command) = command {
            choices.remember(&command);
            if !understands(host, &command) {
                continue;
            }
            if let (ClientCommand::SendMic(pcm), Some(connection)) = (&command, &*quic.borrow()) {
                if quic::send_mic(connection, pcm) {
                    continue;
                }
            }
            // The next movement makes up for a lost one, and gamepads repeat themselves. Nothing
            // would make up for a lost key.
            let expendable = match command {
                ClientCommand::SendGamepad { index, state } => {
                    if !gamepads.is_due(index, state, Instant::now()) {
                        continue;
                    }
                    true
                }
                ClientCommand::SendRawMouse { .. } => true,
                _ => false,
            };
            match (encode(command)?, &*quic.borrow()) {
                (Message::Binary(data), Some(connection))
                    if expendable && connection.send_datagram(data.clone()).is_ok() =>
                {
                    continue;
                }
                (message, _) => message,
            }
        } else {
            let client_ts_us = micros(started);
            text(&ControlMessage::Ping { client_ts_us })?
        };
        match send(&mut sink, message).await {
            // The read loop reports why the host closed.
            Err(ClientError::WebSocket(
                tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed,
            )) => return pending().await,
            result => result?,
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
        ClientCommand::SendGamepad { index, state } => {
            return binary(BinaryFrame::Gamepad { index, state })
        }
        ClientCommand::SendMic(data) => return binary(BinaryFrame::Mic { data }),
        ClientCommand::SelectDisplay(display_id) => ControlMessage::SelectDisplay { display_id },
        ClientCommand::SetFollowMode(mode) => ControlMessage::SetFollowMode { mode },
        ClientCommand::RequestKeyframe => ControlMessage::RequestKeyframe,
        ClientCommand::SetInputMode(mode) => ControlMessage::SetInputMode { mode },
        ClientCommand::SendInput(event) => ControlMessage::InputEvent { event },
        ClientCommand::SendSas => ControlMessage::SendSas,
        ClientCommand::WakeDisplay => ControlMessage::WakeDisplay,
        ClientCommand::SetHostAudioMute(muted) => ControlMessage::SetHostAudioMute { muted },
        ClientCommand::SetShowHostCursor(show) => ControlMessage::SetShowHostCursor { show },
        ClientCommand::SetVideoCodec(codec) => ControlMessage::SetVideoCodec { codec },
        ClientCommand::SetStreamQuality(quality) => ControlMessage::SetStreamQuality { quality },
        ClientCommand::SetKeepHostAwake(enabled) => ControlMessage::SetKeepHostAwake { enabled },
        ClientCommand::SetTargetFps(fps) => ControlMessage::SetTargetFps { fps },
        ClientCommand::SetBitrateLimit(mbps) => ControlMessage::SetBitrateLimit { mbps },
        ClientCommand::SetPreferredResolution { width, height } => {
            ControlMessage::SetPreferredResolution { width, height }
        }
        ClientCommand::HostAction(action) => ControlMessage::HostAction { action },
        ClientCommand::SetPrivacyScreen(enabled) => ControlMessage::SetPrivacyScreen { enabled },
        ClientCommand::SetMediaTransport(pref) => ControlMessage::SetMediaTransport {
            transport: match pref {
                MediaTransportPref::Tcp => MediaTransport::Tcp,
                MediaTransportPref::Auto | MediaTransportPref::Quic => MediaTransport::Quic,
            },
        },
        ClientCommand::SendClipboard(update) => ControlMessage::ClipboardUpdate {
            sequence: update.sequence,
            content_hash: update.content_hash,
            content: update.content,
        },
        ClientCommand::SetCameraMonitor {
            camera_ids,
            listen_mic,
        } => ControlMessage::SetCameraMonitor {
            camera_ids,
            listen_mic,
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
pub(crate) fn ring_provider() -> Arc<CryptoProvider> {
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
    use tokio::net::TcpListener;
    use tokio_rustls::{server::TlsStream, TlsAcceptor};
    use tokio_tungstenite::accept_async;

    use super::*;

    const MAC: &str = "AA:BB:CC:DD:EE:FF";

    type HostSocket = WebSocketStream<TlsStream<TcpStream>>;

    struct TestHost {
        listener: TcpListener,
        acceptor: TlsAcceptor,
        cert_sha256: [u8; 32],
        identity: DeviceIdentity,
        capabilities: Capabilities,
        /// What it says of itself.
        addresses: Vec<String>,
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
                capabilities: Capabilities::CLIPBOARD
                    | Capabilities::HW_ENCODE
                    | Capabilities::AUTO_GAME_MODE,
                addresses: Vec::new(),
            }
        }

        fn address(&self) -> String {
            self.listener.local_addr().unwrap().to_string()
        }

        fn connect(
            &self,
            pinned_cert: Option<[u8; 32]>,
        ) -> (IrisClient, mpsc::Receiver<ClientEvent>) {
            Self::connect_to(vec![self.address()], pinned_cert)
        }

        fn connect_to(
            addresses: Vec<String>,
            pinned_cert: Option<[u8; 32]>,
        ) -> (IrisClient, mpsc::Receiver<ClientEvent>) {
            let (sender, events) = mpsc::channel(64);
            let options = ConnectOptions {
                addresses,
                identity: DeviceIdentity::generate(),
                device_name: "laptop".into(),
                pinned_cert,
                media_transport: MediaTransportPref::Quic,
                hevc: true,
                camera_monitor: false,
                remote_control: false,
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
                    capabilities: self.capabilities,
                    addresses: self.addresses.clone(),
                    mac_addresses: vec![MAC.into()],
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

        /// Accepts one client that needs no pairing.
        async fn admit(&self, events: &mut mpsc::Receiver<ClientEvent>) -> HostSocket {
            let mut socket = self.authenticate(PROTOCOL_VERSION).await;
            say(&mut socket, accepted()).await;
            let event = events.recv().await;
            assert!(
                matches!(event, Some(ClientEvent::Connected(_))),
                "{event:?}"
            );
            socket
        }
    }

    /// Checks that the next event is this attempt to reconnect, and returns the reason.
    async fn reconnecting(events: &mut mpsc::Receiver<ClientEvent>, expected: u32) -> String {
        match events.recv().await {
            Some(ClientEvent::Reconnecting { attempt, reason }) if attempt == expected => reason,
            event => panic!("expected attempt {expected}, got {event:?}"),
        }
    }

    async fn assert_ended(events: &mut mpsc::Receiver<ClientEvent>, reason: &str) {
        let end = ClientEvent::Disconnected(reason.into());
        assert_eq!(events.recv().await, Some(end));
        assert_eq!(events.recv().await, None);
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
            reason: None,
        }
    }

    #[tokio::test]
    async fn a_remote_never_starts_a_session_with_a_host_that_would_stream() {
        let host = TestHost::start().await;
        let (sender, mut events) = mpsc::channel(64);
        let options = ConnectOptions {
            addresses: vec![host.address()],
            identity: DeviceIdentity::generate(),
            device_name: "phone".into(),
            pinned_cert: None,
            media_transport: MediaTransportPref::Tcp,
            hevc: false,
            camera_monitor: false,
            remote_control: true,
        };
        let _client = IrisClient::connect(&Handle::current(), options, sender);
        let (tcp, _) = host.listener.accept().await.unwrap();
        let tls = host.acceptor.accept(tcp).await.unwrap();
        let mut socket = accept_async(tls).await.unwrap();
        let ControlMessage::ClientHello(hello) = next_control(&mut socket).await.unwrap() else {
            panic!("expected client_hello")
        };
        assert_eq!(hello.capabilities, Capabilities::REMOTE_CONTROL);
        let old = ControlMessage::ServerHello(ServerHello {
            protocol_version: PROTOCOL_VERSION,
            public_key: host.identity.public_key(),
            device_name: "desk".into(),
            capabilities: host.capabilities,
            addresses: Vec::new(),
            mac_addresses: Vec::new(),
        });
        say(&mut socket, old).await;
        assert_ended(&mut events, &ClientError::NoRemoteControl.to_string()).await;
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
                reason: None,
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
                address: host.address(),
                advertised_addresses: Vec::new(),
                mac_addresses: vec![MAC.into()],
                device_id: host.identity.device_id(),
                capabilities: host.capabilities,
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
            codec: VideoCodec::H264,
            timestamp_us: 1,
            display_gen: 3,
            data: bytes::Bytes::from_static(&[1, 2]),
        };
        let packet = Bytes::from_static(&[7, 8]);
        let audio = BinaryFrame::Audio {
            timestamp_us: 1,
            data: packet.clone(),
        };
        let rumble = BinaryFrame::GamepadRumble {
            index: 1,
            low_freq: 2,
            high_freq: 3,
        };
        for frame in [&video, &audio, &rumble] {
            let mut encoded = BytesMut::new();
            frame.encode(&mut encoded);
            let message = Message::Binary(encoded.freeze());
            socket.send(message).await.unwrap();
        }
        assert_eq!(events.recv().await, Some(ClientEvent::VideoFrame(video)));
        assert_eq!(
            events.recv().await,
            Some(ClientEvent::AudioPacket {
                timestamp_us: 1,
                data: packet
            })
        );
        assert_eq!(
            events.recv().await,
            Some(ClientEvent::GamepadRumble {
                index: 1,
                low_freq: 2,
                high_freq: 3,
            })
        );

        for grabbed in [true, false] {
            say(&mut socket, ControlMessage::MouseGrabChanged { grabbed }).await;
            let event = ClientEvent::MouseGrabChanged(grabbed);
            assert_eq!(events.recv().await, Some(event));
        }
        let enabled = false;
        say(&mut socket, ControlMessage::SetPrivacyScreen { enabled }).await;
        assert_eq!(events.recv().await, Some(ClientEvent::PrivacyScreenEnded));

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

    /// Turns every client away at the certificate, as a stranger does.
    fn refuse_all(stranger: TestHost) {
        tokio::spawn(async move {
            loop {
                let (tcp, _) = stranger.listener.accept().await.unwrap();
                assert!(stranger.acceptor.accept(tcp).await.is_err());
            }
        });
    }

    #[tokio::test]
    async fn the_first_address_that_leads_to_the_host_is_used() {
        let mut host = TestHost::start().await;
        let stranger = TestHost::start().await;
        // The first is reserved for documentation, so nothing answers there.
        let addresses = vec!["192.0.2.1:7890".into(), stranger.address(), host.address()];
        refuse_all(stranger);
        let started = Instant::now();
        let (_client, mut events) = TestHost::connect_to(addresses, Some(host.cert_sha256));
        let mut socket = host.authenticate(PROTOCOL_VERSION).await;
        // The one that is silent costs its head start, not its whole time.
        assert!(started.elapsed() < FAILOVER_TIMEOUT);
        say(&mut socket, accepted()).await;
        let Some(ClientEvent::Connected(connected)) = events.recv().await else {
            panic!("expected connected")
        };
        assert_eq!(connected.address, host.address());

        // The stranger does not end the session while the host is away.
        let address = host.listener.local_addr().unwrap();
        host.listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        drop(socket);
        reconnecting(&mut events, 1).await;
        reconnecting(&mut events, 2).await;
        host.listener = TcpListener::bind(address).await.unwrap();
        host.authenticate(PROTOCOL_VERSION).await;
    }

    #[tokio::test]
    async fn a_lost_host_is_found_where_it_said_it_would_be() {
        let mut host = TestHost::start().await;
        let elsewhere = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = elsewhere.local_addr().unwrap().to_string();
        host.addresses = vec!["not an address".into(), other.clone()];
        let (_client, mut events) = host.connect(None);
        let mut socket = host.authenticate(PROTOCOL_VERSION).await;
        say(&mut socket, accepted()).await;
        let Some(ClientEvent::Connected(connected)) = events.recv().await else {
            panic!("expected connected")
        };
        assert_eq!(connected.advertised_addresses, [other.as_str()]);

        host.listener = elsewhere;
        drop(socket);
        reconnecting(&mut events, 1).await;
        let mut socket = host.authenticate(PROTOCOL_VERSION).await;
        say(&mut socket, accepted()).await;
        let Some(ClientEvent::Connected(connected)) = events.recv().await else {
            panic!("expected connected")
        };
        assert_eq!(connected.address, other);
    }

    #[tokio::test]
    async fn a_changed_certificate_is_reported_if_no_address_leads_to_the_host() {
        let stranger = TestHost::start().await;
        let closed = TestHost::start().await.address();
        let addresses = vec![closed.clone(), stranger.address(), closed];
        refuse_all(stranger);
        let (_client, mut events) = TestHost::connect_to(addresses, Some([0; 32]));
        assert_ended(&mut events, &ClientError::CertificateChanged.to_string()).await;
    }

    #[tokio::test]
    async fn refusals_end_the_session() {
        let host = TestHost::start().await;
        let (_client, mut events) = host.connect(None);
        let mut socket = host.authenticate(PROTOCOL_VERSION).await;
        let rejected = ControlMessage::AuthResult {
            status: AuthStatus::Rejected,
            session_token: None,
            reason: None,
        };
        say(&mut socket, rejected).await;
        let reason = ClientError::Rejected.to_string();
        assert_eq!(events.recv().await, Some(ClientEvent::Disconnected(reason)));

        // Without a reason, a person has declined.
        let declined = ClientError::PairingDeclined.to_string();
        for (reason, shown) in [(Some("Ask later".into()), "Ask later"), (None, &*declined)] {
            let (_client, mut events) = host.connect(None);
            let mut socket = host.authenticate(PROTOCOL_VERSION).await;
            let answer = |status, reason| ControlMessage::AuthResult {
                status,
                session_token: None,
                reason,
            };
            say(&mut socket, answer(AuthStatus::PairingRequired, None)).await;
            assert!(matches!(
                events.recv().await,
                Some(ClientEvent::AwaitingApproval { .. })
            ));
            let accepted = false;
            say(&mut socket, ControlMessage::PairDecision { accepted }).await;
            say(&mut socket, answer(AuthStatus::Rejected, reason)).await;
            let end = ClientEvent::Disconnected(shown.into());
            assert_eq!(events.recv().await, Some(end));
        }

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

    #[tokio::test]
    async fn reconnects_and_restores_the_users_choices() {
        let mut host = TestHost::start().await;
        let (client, mut events) = host.connect(None);
        let mut socket = host.admit(&mut events).await;
        let display = |id: &str| ControlMessage::SelectDisplay {
            display_id: id.into(),
        };
        let follow = ControlMessage::SetFollowMode {
            mode: FollowMode::Cursor,
        };
        client.send(ClientCommand::SelectDisplay("left".into()));
        client.send(ClientCommand::SetFollowMode(FollowMode::Cursor));
        client.send(ClientCommand::SetHostAudioMute(true));
        client.send(ClientCommand::SetShowHostCursor(true));
        assert_eq!(heard(&mut socket).await, text(&display("left")).unwrap());
        assert_eq!(heard(&mut socket).await, text(&follow).unwrap());
        let mute = ControlMessage::SetHostAudioMute { muted: true };
        assert_eq!(heard(&mut socket).await, text(&mute).unwrap());
        let cursor = ControlMessage::SetShowHostCursor { show: true };
        assert_eq!(heard(&mut socket).await, text(&cursor).unwrap());

        // The host disappears, port and all.
        let address = host.listener.local_addr().unwrap();
        host.listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lost = Instant::now();
        drop(socket);
        reconnecting(&mut events, 1).await;
        assert!(lost.elapsed() < Duration::from_secs(1));
        client.send(ClientCommand::SendSas);
        client.send(ClientCommand::SelectDisplay("right".into()));
        client.send(ClientCommand::SetInputMode(InputMode::Game));
        reconnecting(&mut events, 2).await;

        host.listener = TcpListener::bind(address).await.unwrap();
        let mut socket = loop {
            tokio::select! {
                socket = host.authenticate(PROTOCOL_VERSION) => break socket,
                event = events.recv() => {
                    assert!(matches!(event, Some(ClientEvent::Reconnecting { .. })), "{event:?}");
                }
            }
        };
        say(&mut socket, accepted()).await;
        assert!(matches!(
            events.recv().await,
            Some(ClientEvent::Connected(_))
        ));
        client.send(ClientCommand::RequestKeyframe);
        let game = ControlMessage::SetInputMode {
            mode: InputMode::Game,
        };
        // Without the key combination pressed during the outage.
        for expected in [
            display("right"),
            follow,
            game,
            mute,
            cursor,
            ControlMessage::RequestKeyframe,
        ] {
            assert_eq!(heard(&mut socket).await, text(&expected).unwrap());
        }

        // Each loss counts from the start.
        drop(socket);
        reconnecting(&mut events, 1).await;
    }

    #[tokio::test]
    async fn hosts_are_asked_only_for_what_they_know() {
        let mut host = TestHost::start().await;
        let ask = ControlMessage::SetVideoCodec {
            codec: VideoCodec::Hevc,
        };
        let sharp = ControlMessage::SetStreamQuality {
            quality: StreamQuality::Sharp,
        };
        let awake = ControlMessage::SetKeepHostAwake { enabled: true };
        let fast = ControlMessage::SetTargetFps { fps: 120 };
        let limit = ControlMessage::SetBitrateLimit { mbps: 50 };
        let (width, height) = (2560, 1600);
        let matching = ControlMessage::SetPreferredResolution { width, height };
        let pcm = Bytes::from_static(&[1, 2]);
        let mic = encode(ClientCommand::SendMic(pcm.clone())).unwrap();
        let action = HostAction::Lock;
        let lock = ControlMessage::HostAction { action };
        let privacy = ControlMessage::SetPrivacyScreen { enabled: true };
        let keyframe = ControlMessage::RequestKeyframe;
        let (client, mut events) = host.connect(None);
        let mut socket = host.admit(&mut events).await;
        client.send(ClientCommand::SetVideoCodec(VideoCodec::Hevc));
        client.send(ClientCommand::SetStreamQuality(StreamQuality::Sharp));
        client.send(ClientCommand::SetKeepHostAwake(true));
        client.send(ClientCommand::SetTargetFps(120));
        client.send(ClientCommand::SetBitrateLimit(50));
        client.send(ClientCommand::SetPreferredResolution { width, height });
        client.send(ClientCommand::HostAction(action));
        client.send(ClientCommand::SendMic(pcm.clone()));
        client.send(ClientCommand::SetPrivacyScreen(true));
        let tcp = ClientCommand::SetMediaTransport(MediaTransportPref::Tcp);
        client.send(tcp);
        client.send(ClientCommand::RequestKeyframe);
        assert_eq!(heard(&mut socket).await, text(&keyframe).unwrap());

        // The host comes back in a newer version, and then in the old one again.
        let old = host.capabilities;
        for (capabilities, expected) in [
            (old | Capabilities::HEVC, vec![&ask, &ask, &keyframe]),
            (old | Capabilities::STREAM_QUALITY, vec![&sharp, &keyframe]),
            (old | Capabilities::KEEP_AWAKE, vec![&awake, &keyframe]),
            (old | Capabilities::TARGET_FPS, vec![&fast, &keyframe]),
            (old | Capabilities::BITRATE_LIMIT, vec![&limit, &keyframe]),
            (
                old | Capabilities::MATCH_RESOLUTION,
                vec![&matching, &keyframe],
            ),
            // Only the one from now, because actions aren't repeated.
            (old | Capabilities::HOST_ACTIONS, vec![&lock, &keyframe]),
            (
                old | Capabilities::PRIVACY_SCREEN,
                vec![&privacy, &keyframe],
            ),
            (old, vec![&keyframe]),
        ] {
            host.capabilities = capabilities;
            drop(socket);
            reconnecting(&mut events, 1).await;
            socket = host.admit(&mut events).await;
            client.send(ClientCommand::SetVideoCodec(VideoCodec::Hevc));
            client.send(ClientCommand::HostAction(action));
            client.send(ClientCommand::RequestKeyframe);
            for message in expected {
                assert_eq!(heard(&mut socket).await, text(message).unwrap());
            }
        }

        host.capabilities = old | Capabilities::MIC;
        drop(socket);
        reconnecting(&mut events, 1).await;
        socket = host.admit(&mut events).await;
        client.send(ClientCommand::SendMic(pcm));
        assert_eq!(heard(&mut socket).await, mic);
    }

    #[tokio::test]
    async fn only_hosts_with_gamepads_get_them_and_hear_of_a_release_again() {
        let mut host = TestHost::start().await;
        let gamepad = |lx| {
            let state = GamepadState {
                lx,
                ..Default::default()
            };
            (0, state)
        };
        let press = |client: &IrisClient, lx| {
            let (index, state) = gamepad(lx);
            client.send(ClientCommand::SendGamepad { index, state });
        };
        let (client, mut events) = host.connect(None);
        let mut socket = host.admit(&mut events).await;
        press(&client, 5);
        client.send(ClientCommand::RequestKeyframe);
        let keyframe = text(&ControlMessage::RequestKeyframe).unwrap();
        assert_eq!(heard(&mut socket).await, keyframe);

        host.capabilities = host.capabilities | Capabilities::GAMEPAD;
        drop(socket);
        reconnecting(&mut events, 1).await;
        let mut socket = host.admit(&mut events).await;
        press(&client, 5);
        let mut frames = Vec::new();
        while frames.len() < 7 {
            // Twice more by itself, and then the release four times.
            if frames.len() == 3 {
                press(&client, 0);
            }
            let Message::Binary(data) = heard(&mut socket).await else {
                panic!("expected a binary frame")
            };
            let BinaryFrame::Gamepad { index, state } = BinaryFrame::decode(data).unwrap() else {
                panic!("expected a gamepad")
            };
            frames.push((index, state));
        }
        assert_eq!(frames[..3], [gamepad(5); 3]);
        assert_eq!(frames[3..], [gamepad(0); 4]);
        let more = timeout(Duration::from_millis(300), heard(&mut socket)).await;
        assert!(more.is_err(), "{more:?}");
    }

    #[tokio::test]
    async fn a_silent_host_counts_as_lost() {
        let host = TestHost::start().await;
        let (_client, mut events) = host.connect(None);
        let _socket = host.admit(&mut events).await;
        let reason = timeout(Duration::from_secs(6), reconnecting(&mut events, 1))
            .await
            .unwrap();
        assert_eq!(reason, ClientError::TimedOut.to_string());
    }

    #[tokio::test]
    async fn a_link_that_takes_no_data_counts_as_lost() {
        let stuck = futures_util::sink::unfold((), |(), _: Message| {
            pending::<Result<(), tungstenite::Error>>()
        });
        let (_sender, mut commands) = mpsc::unbounded_channel();
        let mut choices = Choices::default();
        let quic = watch::Sender::new(None);
        let write = write_loop(
            Box::pin(stuck),
            Capabilities::default(),
            &mut commands,
            &mut choices,
            &quic,
            Instant::now(),
        );
        let result = timeout(Duration::from_secs(5), write).await.unwrap();
        assert!(matches!(result, Err(ClientError::TimedOut)), "{result:?}");
    }

    #[tokio::test]
    async fn refusals_end_the_reconnecting() {
        let mut host = TestHost::start().await;
        // Pairing is required again once the host's user has removed this device.
        for status in [AuthStatus::Rejected, AuthStatus::PairingRequired] {
            let (_client, mut events) = host.connect(None);
            drop(host.admit(&mut events).await);
            reconnecting(&mut events, 1).await;
            let mut socket = host.authenticate(PROTOCOL_VERSION).await;
            let refusal = ControlMessage::AuthResult {
                status,
                session_token: None,
                reason: None,
            };
            say(&mut socket, refusal).await;
            assert_ended(&mut events, &ClientError::Rejected.to_string()).await;
        }

        // Even a host that was not pinned must stay the same.
        let (_client, mut events) = host.connect(None);
        drop(host.admit(&mut events).await);
        reconnecting(&mut events, 1).await;
        host.acceptor = TestHost::start().await.acceptor;
        let (tcp, _) = host.listener.accept().await.unwrap();
        assert!(host.acceptor.accept(tcp).await.is_err());
        assert_ended(&mut events, &ClientError::CertificateChanged.to_string()).await;
    }

    #[tokio::test]
    async fn deliberate_ends_do_not_reconnect() {
        let host = TestHost::start().await;
        let (client, mut events) = host.connect(None);
        let _socket = host.admit(&mut events).await;
        client.send(ClientCommand::Disconnect);
        assert_ended(&mut events, "Disconnected").await;

        let (_client, mut events) = host.connect(None);
        let mut socket = host.admit(&mut events).await;
        socket.close(None).await.unwrap();
        assert_ended(&mut events, &ClientError::EndedByHost.to_string()).await;

        let (client, mut events) = host.connect(None);
        drop(host.admit(&mut events).await);
        reconnecting(&mut events, 1).await;
        let asked = Instant::now();
        client.send(ClientCommand::Disconnect);
        assert_ended(&mut events, "Disconnected").await;
        assert!(asked.elapsed() < FIRST_RETRY);
    }

    #[test]
    fn retries_slow_down_to_a_limit() {
        let delays = [1, 2, 3, 4, 5, 6, u32::MAX].map(|n| retry_delay(n).as_millis());
        assert_eq!(delays, [500, 1000, 2000, 4000, 5000, 5000, 5000]);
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
