//! One client's WebSocket: the handshake, then control messages, input and video.
//! `docs/PROTOCOL.md` is the specification.

use std::{
    any::Any,
    collections::HashMap,
    future::pending,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        mpsc::{channel, Receiver, Sender, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use axum::extract::ws::{Message, WebSocket};
use base64::{prelude::BASE64_URL_SAFE_NO_PAD, Engine};
use bytes::BytesMut;
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use iris_proto::{
    auth::{content_sha256, verify_challenge, DeviceId},
    frame::{BinaryFrame, GamepadState, MAX_GAMEPADS},
    protocol::{
        valid_target_fps, AuthStatus, Capabilities, ClientHello, ClipboardContent, ControlMessage,
        DesktopState, DisplayInfo, FollowMode, InputEvent, InputMode, MediaTransport, ServerHello,
        StreamQuality, VideoCodec, AUTO_BITRATE, AUTO_FPS, BITRATE_LIMITS, DEFAULT_TARGET_FPS,
        PROTOCOL_VERSION,
    },
};
use iris_voxl::{
    cursor_shape::CursorShapeTracker,
    encoder_trait::{create_encoder, EncoderConfig, Frame, FrameFormat, Plane, VideoEncoder},
    follow::FollowController,
    gamepad::RumbleEvent,
    keep_awake::KeepAwakeGuard,
    mouse_grab::MouseGrabDetector,
};
use parking_lot::{Condvar, Mutex};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{interval, timeout, MissedTickBehavior},
};

use crate::{
    backend::Microphone,
    clean_name, discovery, monitor,
    quic::{self, Deliveries, Delivery},
    server::{Host, Live},
    ActiveSessionInfo, CapturedFrame, HostBackend, HostSessionEvent, PairingPrompt,
    SessionPermissions,
};

/// For each step of the handshake that a program answers.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// For each step that a person answers.
const PERSON_TIMEOUT: Duration = Duration::from_secs(120);
const PING_INTERVAL: Duration = Duration::from_secs(5);
/// Clients answer pings, so one that is silent for this long is gone.
pub(crate) const SILENCE_TIMEOUT: Duration = Duration::from_secs(20);
/// How often displays, the desktop and the pairing are checked.
pub(crate) const TICK: Duration = Duration::from_millis(500);
/// How often the cursor and the active window are looked up while following them.
const FOLLOW_TICK: Duration = Duration::from_millis(50);
/// How often to look whether a game has grabbed the mouse.
const MOUSE_GRAB_TICK: Duration = Duration::from_millis(100);
/// How often to look what the cursor looks like.
const CURSOR_SHAPE_TICK: Duration = Duration::from_millis(50);
const STATS_INTERVAL: Duration = Duration::from_secs(1);
const STREAM_RETRY: Duration = Duration::from_secs(2);
/// A client whose microphone is silent for this long has turned it off.
const MIC_IDLE: Duration = Duration::from_secs(2);

const MIN_KBPS: u32 = 500;
/// The slowest that [`AUTO_FPS`] gets.
const BASE_FPS: u32 = 60;

fn frame_time(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps))
}

/// What a client is told when its request to pair reaches nobody.
const NOBODY_TO_ASK: &str =
    "Host is not accepting pairing requests right now — open Iris on the host to approve";

/// What a client is told while sharing is off.
pub(crate) const PAUSED: &str = "Sharing is paused on this host";

/// Why a session ended, for the log.
pub(crate) type Ended = String;

pub(crate) async fn run(host: Arc<Host>, mut socket: WebSocket) {
    let cancel = host.cancel.clone();
    let shaken = tokio::select! {
        _ = cancel.cancelled() => return,
        shaken = handshake(&host, &mut socket) => shaken,
    };
    let client = match shaken {
        Ok(client) => client,
        Err(why) => {
            log::info!("client refused: {why}");
            let _ = timeout(Duration::from_secs(1), socket.send(Message::Close(None))).await;
            return;
        }
    };

    let id = DeviceId::from_public_key(&client.public_key);
    let name = clean_name(&client.device_name);
    log::info!("{name} ({id}) connected");
    let monitor = client.capabilities.contains(Capabilities::CAMERA_MONITOR);
    let why = if monitor {
        monitor::serve(host, socket, client).await
    } else {
        serve(host, socket, client).await
    };
    log::info!("{name} ({id}) disconnected: {why}");
}

pub(crate) fn json(message: &ControlMessage) -> Result<String, Ended> {
    serde_json::to_string(message).map_err(|e| e.to_string())
}

async fn send(socket: &mut WebSocket, message: &ControlMessage) -> Result<(), Ended> {
    let text = Message::Text(json(message)?.into());
    timeout(STEP_TIMEOUT, socket.send(text))
        .await
        .map_err(|_| "the client stopped reading")?
        .map_err(|e| e.to_string())
}

/// Waits for the handshake message `pick` takes, ignoring everything else.
async fn expect<T>(
    socket: &mut WebSocket,
    limit: Duration,
    pick: impl Fn(ControlMessage) -> Option<T>,
) -> Result<T, Ended> {
    let wait = async {
        loop {
            match socket.recv().await {
                Some(Ok(Message::Text(text))) => {
                    let message = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                    if let Some(found) = pick(message) {
                        return Ok(found);
                    }
                }
                Some(Ok(Message::Close(_))) | None => return Err("closed by the client".into()),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.to_string()),
            }
        }
    };
    timeout(limit, wait)
        .await
        .map_err(|_| "handshake timed out")?
}

/// Returns once the client has proved its identity and is paired. Everything but the final
/// `accepted` has been sent.
async fn handshake(host: &Host, socket: &mut WebSocket) -> Result<ClientHello, Ended> {
    let client = expect(socket, STEP_TIMEOUT, |m| match m {
        ControlMessage::ClientHello(hello) => Some(hello),
        _ => None,
    })
    .await?;
    let host_key = host.identity.public_key();
    let hello = ControlMessage::ServerHello(ServerHello {
        protocol_version: PROTOCOL_VERSION,
        public_key: host_key,
        device_name: host.device_name.clone(),
        capabilities: host.backend.capabilities()
            | Capabilities::MULTI_MONITOR
            | Capabilities::FILE_TRANSFER
            | Capabilities::KEEP_AWAKE
            | Capabilities::TARGET_FPS
            | Capabilities::BITRATE_LIMIT
            | Capabilities::REMOTE_CONTROL
            | if host.quic {
                Capabilities::QUIC_MEDIA
            } else {
                Capabilities::default()
            }
            | if *host.camera_monitor.borrow() {
                Capabilities::CAMERA_MONITOR
            } else {
                Capabilities::default()
            },
        // Looked up for every client, because laptops move between networks.
        addresses: discovery::reachable_addresses(host.bind_addr),
        mac_addresses: crate::mac::addresses(host.bind_addr),
    });
    send(socket, &hello).await?;
    if client.protocol_version != PROTOCOL_VERSION {
        return Err(format!("protocol version {}", client.protocol_version));
    }

    let nonce: [u8; 32] = rand::random();
    send(socket, &ControlMessage::AuthChallenge { nonce }).await?;
    let signature = expect(socket, STEP_TIMEOUT, |m| match m {
        ControlMessage::AuthResponse { signature } => Some(signature),
        _ => None,
    })
    .await?;
    let rejected = ControlMessage::AuthResult {
        status: AuthStatus::Rejected,
        session_token: None,
        reason: None,
    };
    if let Err(e) = verify_challenge(&client.public_key, &host_key, &nonce, &signature) {
        send(socket, &rejected).await?;
        return Err(e.to_string());
    }
    if host.trust.is_blocked(&client.public_key) {
        send(socket, &rejected).await?;
        return Err("the user has blocked it".into());
    }
    if host.refuses(&client.public_key) {
        send(socket, &rejected).await?;
        return Err("the user has just disconnected it".into());
    }
    if !host.is_sharing() {
        let paused = ControlMessage::AuthResult {
            status: AuthStatus::Rejected,
            session_token: None,
            reason: Some(PAUSED.into()),
        };
        send(socket, &paused).await?;
        return Err(PAUSED.into());
    }
    if host.trust.is_trusted(&client.public_key) {
        return Ok(client);
    }

    let required = ControlMessage::AuthResult {
        status: AuthStatus::PairingRequired,
        session_token: None,
        reason: None,
    };
    send(socket, &required).await?;
    expect(socket, PERSON_TIMEOUT, |m| {
        matches!(m, ControlMessage::PairRequest).then_some(())
    })
    .await?;
    let paired = pair(host, socket, &client).await;
    let accepted = paired.is_ok();
    send(socket, &ControlMessage::PairDecision { accepted }).await?;
    if let Err(why) = &paired {
        let rejected = ControlMessage::AuthResult {
            status: AuthStatus::Rejected,
            session_token: None,
            reason: [NOBODY_TO_ASK, PAUSED]
                .contains(&why.as_str())
                .then(|| why.clone()),
        };
        send(socket, &rejected).await?;
    }
    paired.map(|()| client)
}

/// Asks the host's user about a client and remembers a yes.
async fn pair(host: &Host, socket: &mut WebSocket, client: &ClientHello) -> Result<(), Ended> {
    if !host.is_sharing() {
        return Err(PAUSED.into());
    }
    let (responder, answer) = oneshot::channel();
    let name = clean_name(&client.device_name);
    let prompt = PairingPrompt {
        device_id: DeviceId::from_public_key(&client.public_key).to_string(),
        device_name: name.clone(),
        public_key: client.public_key,
        responder,
    };
    host.pairing.try_send(prompt).map_err(|_| NOBODY_TO_ASK)?;
    let accepted = tokio::select! {
        // The answer may be gone for the same reason.
        biased;
        () = host.paused() => return Err(PAUSED.into()),
        answer = answer => answer.map_err(|_| NOBODY_TO_ASK)?,
        // Takes no message, so it returns only when the time is up or the client leaves.
        gone = expect(socket, PERSON_TIMEOUT, |_| None::<()>) => return gone,
    };
    if !accepted {
        return Err("pairing declined".into());
    }
    if host.trust.is_blocked(&client.public_key) {
        return Err("the user has blocked it meanwhile".into());
    }
    host.trust
        .add_trusted(&client.public_key, &name)
        .map_err(|e| {
            log::error!("cannot save the pairing: {e}");
            e.to_string()
        })
}

async fn serve(host: Arc<Host>, socket: WebSocket, client: ClientHello) -> Ended {
    let (sink, mut incoming) = socket.split();
    // A client that doesn't even read this many replies is not worth keeping.
    let (out, out_rx) = mpsc::channel(64);
    // Short, so that a slow connection skips pictures instead of piling up old ones.
    let (video, video_rx) = mpsc::channel(1);
    let deliveries = Arc::new(Deliveries::default());
    let generation = Arc::new(AtomicU32::new(0));
    let audio = client
        .capabilities
        .contains(Capabilities::AUDIO)
        .then(|| host.backend.audio())
        .flatten();
    let (permissions, mut allowed) = watch::channel(SessionPermissions::default());
    let (attach, mut attached) = mpsc::channel(1);
    let (quic_input, mut quic_inputs) = mpsc::channel(64);
    let mut clipboard = host.backend.clipboard();
    let mut privacy_exit = host.privacy_exit.subscribe();
    let mut session = Session::new(
        host.clone(),
        client,
        out,
        video,
        deliveries.clone(),
        generation.clone(),
        permissions,
        attach,
    );
    let sending = write(
        sink,
        out_rx,
        audio,
        video_rx,
        generation,
        allowed.clone(),
        session.route.subscribe(),
        deliveries,
    );
    let writer = tokio::spawn(sending);
    let why: Result<(), Ended> = async {
        session.start()?;
        let mut tick = interval(TICK);
        let mut follow_tick = interval(FOLLOW_TICK);
        follow_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut mouse_grab_tick = interval(MOUSE_GRAB_TICK);
        mouse_grab_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // Clients that don't know the message would hang up.
        let auto_game_mode = session
            .client
            .capabilities
            .contains(Capabilities::AUTO_GAME_MODE);
        let mut cursor_shape_tick = interval(CURSOR_SHAPE_TICK);
        cursor_shape_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let cursor_shapes = session
            .client
            .capabilities
            .contains(Capabilities::CURSOR_SHAPE);
        let mut heard = Instant::now();
        loop {
            let quic = session.route.borrow().quic.clone();
            tokio::select! {
                _ = host.cancel.cancelled() => return Err("the host is stopping".into()),
                Some(connection) = attached.recv() => {
                    tokio::spawn(quic::read(connection.clone(), quic_input.clone()));
                    session.take_route(Some(connection))?;
                }
                Some(why) = async { Some(quic.as_ref()?.closed().await) } => {
                    log::info!("media goes back to TCP: {why}");
                    session.detach_quic()?;
                }
                Some(frame) = quic_inputs.recv() => session.receive(Message::Binary(frame))?,
                changed = allowed.changed() => {
                    changed.map_err(|_| "disconnected by the user")?;
                    session.permissions_changed()?;
                }
                Ok(()) = privacy_exit.changed() => session.privacy_exit()?,
                _ = tick.tick() => {
                    if heard.elapsed() > SILENCE_TIMEOUT {
                        return Err("the connection was lost".into());
                    }
                    session.tick()?;
                }
                _ = follow_tick.tick(), if session.follow.mode() != FollowMode::Off => {
                    session.follow()?;
                }
                _ = mouse_grab_tick.tick(), if auto_game_mode => session.watch_mouse_grab()?,
                // Not while the video shows the cursor anyway.
                _ = cursor_shape_tick.tick(), if cursor_shapes && !session.show_cursor => {
                    session.watch_cursor_shape()?;
                }
                content = copied(&mut clipboard) => session.share_clipboard(content)?,
                message = incoming.next() => {
                    heard = Instant::now();
                    match message {
                        Some(Ok(message)) => session.receive(message)?,
                        Some(Err(e)) => return Err(e.to_string()),
                        None => return Err("closed by the client".into()),
                    }
                }
            }
        }
    }
    .await;
    // Closes the channels, after which the writer says goodbye.
    drop(session);
    let abort = writer.abort_handle();
    if timeout(Duration::from_secs(1), writer).await.is_err() {
        abort.abort();
    }
    why.err().unwrap_or_default()
}

/// Waits for something new on the host's clipboard.
async fn copied(clipboard: &mut watch::Receiver<Option<ClipboardContent>>) -> ClipboardContent {
    while clipboard.changed().await.is_ok() {
        if let Some(content) = clipboard.borrow_and_update().clone() {
            return content;
        }
    }
    // The backend has no clipboard.
    pending().await
}

/// Sends control messages before video, so that a `display_changed` precedes its frames. Sound goes
/// before video too, because gaps in it are heard.
///
/// While there is a QUIC connection, it takes the sound and video. The WebSocket never waits for it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write(
    mut sink: SplitSink<WebSocket, Message>,
    mut out: mpsc::Receiver<Message>,
    mut audio: Option<mpsc::Receiver<BinaryFrame>>,
    mut video: mpsc::Receiver<BinaryFrame>,
    generation: Arc<AtomicU32>,
    allowed: watch::Receiver<SessionPermissions>,
    route: watch::Receiver<Route>,
    deliveries: Arc<Deliveries>,
) {
    let mut ping = interval(PING_INTERVAL);
    let mut buffer = BytesMut::new();
    // What QUIC has no room for yet. No more is taken meanwhile, which slows the encoder down.
    let mut quic_audio = None;
    let mut quic_video = None;
    loop {
        let message = tokio::select! {
            biased;
            text = out.recv() => match text {
                Some(message) => message,
                None => break,
            },
            _ = ping.tick() => Message::Ping(Default::default()),
            Some(()) = async { quic_audio.as_mut()?.await; Some(()) } => {
                quic_audio = None;
                continue;
            }
            Some(()) = async { quic_video.as_mut()?.await; Some(()) } => {
                quic_video = None;
                continue;
            }
            Some(frame) = async { audio.as_mut()?.recv().await }, if quic_audio.is_none() => {
                // Still taken, so that none of it is left over for later.
                if !allowed.borrow().audio {
                    continue;
                }
                frame.encode(&mut buffer);
                let data = buffer.split().freeze();
                if let Some(connection) = route.borrow().quic.clone() {
                    quic_audio = Some(Box::pin(quic::send_audio(connection, data)));
                    continue;
                }
                Message::Binary(data)
            }
            Some(frame) = video.recv(), if quic_video.is_none() => {
                // First, because the generation moves on after the route.
                let current = generation.load(Ordering::Acquire);
                let Route { quic, since } = route.borrow().clone();
                // Left over from the display before a switch, or from the other route.
                if matches!(frame, BinaryFrame::Video { display_gen, .. }
                    if display_gen != current || display_gen < since)
                {
                    continue;
                }
                frame.encode(&mut buffer);
                let data = buffer.split().freeze();
                if let Some(connection) = quic {
                    let sent = quic::send_video(connection, data, deliveries.clone());
                    quic_video = Some(Box::pin(sent));
                    continue;
                }
                deliveries.stop();
                Message::Binary(data)
            }
        };
        if sink.send(message).await.is_err() {
            return;
        }
    }
    let _ = sink.close().await;
}

/// How media gets to the client.
#[derive(Clone, Default)]
pub(crate) struct Route {
    /// Carries it instead of the WebSocket.
    quic: Option<quinn::Connection>,
    /// The generation that goes this way first. Its keyframe must not take another way than the
    /// frames after it.
    since: u32,
}

/// What a stream shows from now on.
struct Show {
    display: DisplayInfo,
    generation: u32,
    /// The host's own cursor.
    cursor: bool,
    /// As the client asked.
    codec: VideoCodec,
    quality: StreamQuality,
    fps: u32,
    /// In kilobits a second, if the client chose it.
    max_kbps: Option<u32>,
}

/// The threads that capture and encode. They end when this is dropped.
struct Stream {
    show: Sender<Show>,
    task: JoinHandle<()>,
    since: Instant,
}

type ModeGuard = Box<dyn Any + Send>;

struct Session {
    id: u64,
    host: Arc<Host>,
    client: ClientHello,
    /// The client only sends input. `displays` stays empty then, so nothing is ever streamed.
    remote_control: bool,
    allowed: watch::Receiver<SessionPermissions>,
    token: String,
    out: mpsc::Sender<Message>,
    video: mpsc::Sender<BinaryFrame>,
    deliveries: Arc<Deliveries>,
    route: watch::Sender<Route>,
    /// `display_gen` of the current picture. Frames from before it moved on are dropped.
    generation: Arc<AtomicU32>,
    /// As last sent.
    desktop_state: DesktopState,
    displays: Vec<DisplayInfo>,
    active: Option<DisplayInfo>,
    stream: Option<Stream>,
    show_cursor: bool,
    /// What the client asked for.
    codec: VideoCodec,
    quality: StreamQuality,
    target_fps: u32,
    max_kbps: Option<u32>,
    /// What the client has pixels for, if the displays are to match it.
    preferred_resolution: Option<(u32, u32)>,
    /// By ID, what each display was last matched to, and what gives it its own resolution back when
    /// it is dropped. All of them stay matched, so that switching between them takes no time.
    display_modes: HashMap<String, ((u32, u32), Option<ModeGuard>)>,
    follow: FollowController,
    mouse_grab: MouseGrabDetector,
    cursor_shape: CursorShapeTracker,
    mode: InputMode,
    /// To the thread that has the virtual gamepads, since the first input for one. It unplugs them
    /// when this is dropped.
    gamepads: Option<Sender<GamepadInput>>,
    /// Plays the client's microphone while it sends, and when it last did.
    mic: Option<(Microphone, Instant)>,
    /// Set while the client wants the displays to stay on.
    keep_awake: Option<KeepAwakeGuard>,
    /// Set while the client wants the displays to be black.
    privacy_screen: Option<Box<dyn Send + Sync>>,
    /// Of the client's last update, and of ours.
    clipboard_sequence: Option<u64>,
    clipboard_sent: u64,
    /// Of what was last applied or sent, so that it doesn't go back and forth.
    clipboard_hash: Option<[u8; 32]>,
}

/// Cleans up however the session ends.
impl Drop for Session {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        if let Some(connection) = self.route.send_replace(Route::default()).quic {
            connection.close(0u32.into(), b"");
        }
        self.release_all();
        unregister(&self.host, self.id);
    }
}

/// Lists a session as live and tells the host's user. Returns its ID and its token.
pub(crate) fn register(
    host: &Host,
    client: &ClientHello,
    permissions: watch::Sender<SessionPermissions>,
    media: mpsc::Sender<quinn::Connection>,
    camera_monitor: bool,
) -> (u64, String) {
    // Not by host, so that a late request can't hit a session of the next one.
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let trusted = host.trust.list_trusted();
    let trusted = trusted
        .into_iter()
        .find(|c| c.public_key() == Some(client.public_key));
    let info = ActiveSessionInfo {
        session_id: id,
        device_id: DeviceId::from_public_key(&client.public_key).to_string(),
        device_name: trusted.map_or_else(|| clean_name(&client.device_name), |c| c.label),
        permissions: *permissions.borrow(),
        camera_monitor,
        remote_control: client.capabilities.contains(Capabilities::REMOTE_CONTROL),
    };
    let token = BASE64_URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    host.live.lock().push(Live {
        session_id: id,
        public_key: client.public_key,
        permissions,
        token_hash: content_sha256(token.as_bytes()),
        media,
        display_id: None,
    });
    host.tell(HostSessionEvent::Connected(info));
    (id, token)
}

pub(crate) fn unregister(host: &Host, id: u64) {
    // Still locked while unmuting, so that this can't undo what a new session asks for.
    let mut live = host.live.lock();
    live.retain(|l| l.session_id != id);
    if live.is_empty() {
        host.backend.set_audio_muted(false);
    }
    host.tell(HostSessionEvent::Disconnected(id));
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    fn new(
        host: Arc<Host>,
        client: ClientHello,
        out: mpsc::Sender<Message>,
        video: mpsc::Sender<BinaryFrame>,
        deliveries: Arc<Deliveries>,
        generation: Arc<AtomicU32>,
        permissions: watch::Sender<SessionPermissions>,
        media: mpsc::Sender<quinn::Connection>,
    ) -> Self {
        let allowed = permissions.subscribe();
        let (id, token) = register(&host, &client, permissions, media, false);
        Self {
            id,
            host,
            remote_control: client.capabilities.contains(Capabilities::REMOTE_CONTROL),
            client,
            allowed,
            token,
            out,
            video,
            deliveries,
            route: watch::Sender::default(),
            generation,
            desktop_state: DesktopState::Unknown,
            displays: Vec::new(),
            active: None,
            stream: None,
            show_cursor: false,
            codec: VideoCodec::H264,
            quality: StreamQuality::default(),
            target_fps: DEFAULT_TARGET_FPS,
            max_kbps: None,
            preferred_resolution: None,
            display_modes: HashMap::new(),
            follow: FollowController::default(),
            mouse_grab: MouseGrabDetector::default(),
            cursor_shape: CursorShapeTracker::default(),
            mode: InputMode::Desktop,
            gamepads: None,
            mic: None,
            keep_awake: None,
            privacy_screen: None,
            clipboard_sequence: None,
            clipboard_sent: 0,
            clipboard_hash: None,
        }
    }

    fn send(&self, message: &ControlMessage) -> Result<(), Ended> {
        self.out
            .try_send(Message::Text(json(message)?.into()))
            .map_err(|_| "the client stopped reading".into())
    }

    fn start(&mut self) -> Result<(), Ended> {
        // It may have been revoked between the handshake and becoming live.
        if !self.host.trust.is_trusted(&self.client.public_key) {
            return Err("unpaired".into());
        }
        // As may sharing have been turned off.
        if !self.host.is_sharing() {
            return Err(PAUSED.into());
        }
        self.send(&ControlMessage::AuthResult {
            status: AuthStatus::Accepted,
            // It would open the host's files and QUIC, which a remote control has no use for.
            session_token: (!self.remote_control).then(|| self.token.clone()),
            reason: None,
        })?;
        // A sleeping display shows no picture, and on macOS may be missing from the list.
        self.host.backend.wake_display();
        self.send_desktop_state(self.host.backend.desktop_state())?;
        if self.remote_control {
            return Ok(());
        }

        self.displays = self.host.backend.displays().unwrap_or_else(|e| {
            log::warn!("cannot list the displays: {e}");
            Vec::new()
        });
        self.send_displays()?;
        self.restart_stream()
    }

    fn send_desktop_state(&mut self, state: DesktopState) -> Result<(), Ended> {
        self.desktop_state = state;
        self.send(&ControlMessage::DesktopStateChanged { state })
    }

    fn send_displays(&self) -> Result<(), Ended> {
        self.send(&ControlMessage::DisplayList {
            displays: self.displays.clone(),
        })
    }

    fn tick(&mut self) -> Result<(), Ended> {
        if !self.host.trust.is_trusted(&self.client.public_key) {
            return Err("unpaired".into());
        }

        let state = self.host.backend.desktop_state();
        if state != self.desktop_state {
            self.send_desktop_state(state)?;
        }

        if !self.remote_control {
            self.follow_displays()?;
        }
        self.mic.take_if(|(_, last)| last.elapsed() > MIC_IDLE);

        let stopped = self
            .stream
            .as_ref()
            .is_some_and(|s| s.task.is_finished() && s.since.elapsed() > STREAM_RETRY);
        if stopped {
            self.restart_stream()?;
        }
        Ok(())
    }

    /// Tells the client if the displays have changed.
    fn update_displays(&mut self) -> Result<(), Ended> {
        // Displays often can't be listed for a moment while they are being rearranged.
        match self.host.backend.displays() {
            Ok(displays) if displays != self.displays => {
                self.displays = displays;
                // It covers only the displays there were.
                if self.privacy_screen.is_some() {
                    self.cover_displays();
                }
                self.send_displays()
            }
            _ => Ok(()),
        }
    }

    /// Streams the active display again if it has changed.
    fn follow_displays(&mut self) -> Result<(), Ended> {
        self.update_displays()?;
        if self.match_resolution() {
            self.update_displays()?;
        }
        match &self.active {
            Some(active) if self.displays.contains(active) => Ok(()),
            None if self.displays.is_empty() => Ok(()),
            _ => self.restart_stream(),
        }
    }

    /// Gives every display the resolution that the client would like, or its own one back. False if
    /// there was nothing to do.
    fn match_resolution(&mut self) -> bool {
        let wanted = self.preferred_resolution;
        let Some(wanted) = wanted.filter(|_| self.allowed.borrow().input) else {
            let any = !self.display_modes.is_empty();
            self.display_modes.clear();
            return any;
        };
        let (width, height) = wanted;
        // Windows may give all displays their own modes back when one comes or goes.
        let rearranged = self.displays.len() != self.display_modes.len()
            || self
                .displays
                .iter()
                .any(|d| !self.display_modes.contains_key(&d.id));
        self.display_modes
            .retain(|id, _| self.displays.iter().any(|d| d.id == *id));
        let mut any = false;
        for display in &self.displays {
            let (matched, before) = self.display_modes.remove(&display.id).unzip();
            let mut mode = before.flatten();
            if rearranged || matched != Some(wanted) {
                any = true;
                let backend = &self.host.backend;
                match backend.match_resolution(display, width, height) {
                    // The one before is dropped after the new one exists, so nothing is undone in
                    // between.
                    Ok(new) => mode = new,
                    // Not tried again before the client wants another size.
                    Err(e) => log::warn!("cannot match {} to {width}x{height}: {e}", display.id),
                }
            }
            self.display_modes
                .insert(display.id.clone(), (wanted, mode));
        }
        any
    }

    /// How many pictures of `display` to send a second at most.
    fn fps(&self, display: &DisplayInfo) -> u32 {
        match self.target_fps {
            AUTO_FPS => {
                let shown = self.host.backend.refresh_rate(display);
                shown.unwrap_or(BASE_FPS).clamp(BASE_FPS, 120)
            }
            fps => fps,
        }
    }

    /// Keeps what is covered already if that fails.
    fn cover_displays(&mut self) {
        let exit = self.host.privacy_exit.clone();
        let on_exit = Box::new(move || exit.send_modify(|()| {}));
        match self.host.backend.privacy_screen(on_exit) {
            Ok(guard) => self.privacy_screen = Some(guard),
            Err(e) => log::warn!("cannot black out the displays: {e}"),
        }
    }

    /// Someone at this computer wants to see the displays. The client has to know that they do.
    fn privacy_exit(&mut self) -> Result<(), Ended> {
        match self.privacy_screen.take() {
            // Clients that have asked for it know the message, and ignore it if they are older.
            Some(_) => self.send(&ControlMessage::SetPrivacyScreen { enabled: false }),
            None => Ok(()),
        }
    }

    fn follow(&mut self) -> Result<(), Ended> {
        let sample = self.host.backend.focus(&self.displays);
        match self.follow.update(&sample, Instant::now()) {
            Some(id) => self.select(&id),
            None => Ok(()),
        }
    }

    fn watch_mouse_grab(&mut self) -> Result<(), Ended> {
        let sample = self.host.backend.mouse_grab(&self.displays);
        match self.mouse_grab.update(&sample, Instant::now()) {
            Some(grabbed) => self.send(&ControlMessage::MouseGrabChanged { grabbed }),
            None => Ok(()),
        }
    }

    fn watch_cursor_shape(&mut self) -> Result<(), Ended> {
        let sample = self.host.backend.sample_cursor_shape();
        match sample.and_then(|shape| self.cursor_shape.update(shape)) {
            Some(shape) => self.send(&ControlMessage::CursorShape { shape }),
            None => Ok(()),
        }
    }

    /// Streams the active display again as it is now, or the primary one if it is gone.
    fn restart_stream(&mut self) -> Result<(), Ended> {
        let active = self.active.as_ref();
        let display = self
            .displays
            .iter()
            .find(|d| active.is_some_and(|a| a.id == d.id))
            .or(self.displays.first())
            .cloned();
        self.stream(display)
    }

    fn select(&mut self, id: &str) -> Result<(), Ended> {
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            return Ok(());
        }
        match self.displays.iter().find(|d| d.id == id).cloned() {
            Some(display) => self.stream(Some(display)),
            // Unplugged a moment ago, most likely; a new list is on its way.
            None => {
                log::debug!("no display {id:?} to select");
                Ok(())
            }
        }
    }

    fn stream(&mut self, display: Option<DisplayInfo>) -> Result<(), Ended> {
        let generation = self.generation.fetch_add(1, Ordering::Release) + 1;
        self.active = display.clone();
        self.follow
            .set_current(display.as_ref().map(|d| d.id.clone()));
        for live in self.host.live.lock().iter_mut() {
            if live.session_id == self.id {
                live.display_id = display.as_ref().map(|d| d.id.clone());
            }
        }
        let Some(display) = display else {
            self.stream = None;
            return Ok(());
        };
        self.send(&ControlMessage::DisplayChanged {
            display: display.clone(),
        })?;
        let mut show = Show {
            fps: self.fps(&display),
            display,
            generation,
            cursor: self.show_cursor,
            codec: self.codec,
            quality: self.quality,
            max_kbps: self.max_kbps,
        };
        if let Some(stream) = &mut self.stream {
            match stream.show.send(show) {
                Ok(()) => {
                    stream.since = Instant::now();
                    return Ok(());
                }
                // It has failed meanwhile.
                Err(unsent) => show = unsent.0,
            }
        }
        let backend = self.host.backend.clone();
        let video = self.video.clone();
        let deliveries = self.deliveries.clone();
        // Weak, because the writer finishes once the session has dropped its sender.
        let out = self.out.downgrade();
        let (sender, shows) = channel();
        let task = tokio::task::spawn_blocking(move || {
            if let Err(e) = stream(&*backend, show, shows, &video, &deliveries, &out) {
                log::warn!("streaming stopped: {e}");
            }
        });
        self.stream = Some(Stream {
            show: sender,
            task,
            since: Instant::now(),
        });
        Ok(())
    }

    /// Sends media over `quic` from now on, or over the WebSocket, starting with a keyframe.
    fn take_route(&mut self, quic: Option<quinn::Connection>) -> Result<(), Ended> {
        let since = self.generation.load(Ordering::Relaxed) + 1;
        let before = self.route.send_replace(Route { quic, since });
        if let Some(connection) = before.quic {
            connection.close(0u32.into(), b"");
        }
        self.restart_stream()
    }

    fn detach_quic(&mut self) -> Result<(), Ended> {
        if self.route.borrow().quic.is_none() {
            return Ok(());
        }
        self.take_route(None)
    }

    fn permissions_changed(&mut self) -> Result<(), Ended> {
        let allowed = *self.allowed.borrow();
        if !allowed.input {
            self.release_all();
            // The host's user takes over, and has to see the screen for that.
            self.privacy_screen = None;
            if let Some(gamepads) = &self.gamepads {
                let _ = gamepads.send(GamepadInput::ReleaseAll);
            }
        }
        if !allowed.audio {
            self.mic = None;
        }
        if !allowed.clipboard {
            // Either side may copy something else before it is allowed again.
            self.clipboard_hash = None;
        }
        if self.preferred_resolution.is_some() {
            self.follow_displays()?;
        }
        Ok(())
    }

    /// Sends the client what was copied on the host, unless it is what the client just sent.
    fn share_clipboard(&mut self, content: ClipboardContent) -> Result<(), Ended> {
        if !self.client.capabilities.contains(Capabilities::CLIPBOARD)
            || !self.allowed.borrow().clipboard
        {
            return Ok(());
        }
        let content_hash = hash(&content);
        if self.clipboard_hash.replace(content_hash) == Some(content_hash) {
            return Ok(());
        }
        self.clipboard_sent += 1;
        self.send(&ControlMessage::ClipboardUpdate {
            sequence: self.clipboard_sent,
            content_hash,
            content,
        })
    }

    fn receive(&mut self, message: Message) -> Result<(), Ended> {
        match message {
            Message::Text(text) => {
                self.control(serde_json::from_str(&text).map_err(|e| e.to_string())?)
            }
            Message::Binary(data) => {
                match BinaryFrame::decode(data).map_err(|e| e.to_string())? {
                    BinaryFrame::MouseRelative { dx, dy } => {
                        self.input(InputEvent::MouseMoveRel { dx, dy })
                    }
                    BinaryFrame::RawKey { hid_usage, down } => {
                        self.input(InputEvent::RawKey { hid_usage, down })
                    }
                    BinaryFrame::Gamepad { index, state } => self.gamepad(index, state),
                    BinaryFrame::Mic { data } => self.play_mic(&data),
                    BinaryFrame::GamepadRumble { .. }
                    | BinaryFrame::Video { .. }
                    | BinaryFrame::Audio { .. }
                    | BinaryFrame::CameraFrame { .. }
                    | BinaryFrame::HostMic { .. } => {}
                }
                Ok(())
            }
            // The next read reports the end.
            Message::Close(_) | Message::Ping(_) | Message::Pong(_) => Ok(()),
        }
    }

    fn control(&mut self, message: ControlMessage) -> Result<(), Ended> {
        match message {
            ControlMessage::Ping { client_ts_us } => self.send(&ControlMessage::Pong {
                client_ts_us,
                server_ts_us: self.host.started.elapsed().as_micros() as u64,
            })?,
            ControlMessage::SelectDisplay { display_id } => {
                let sample = self.host.backend.focus(&self.displays);
                self.follow.settle(&sample);
                self.select(&display_id)?;
            }
            ControlMessage::SetFollowMode { mode } => self.follow.set_mode(mode),
            // Every stream starts with a keyframe, even if the picture never changes again.
            ControlMessage::RequestKeyframe => self.restart_stream()?,
            ControlMessage::SetVideoCodec { codec } => match codec {
                VideoCodec::Av1 => log::debug!("ignored a request for AV1"),
                _ if codec != self.codec => {
                    self.codec = codec;
                    self.restart_stream()?;
                }
                _ => {}
            },
            ControlMessage::SetStreamQuality { quality } => {
                if quality != self.quality {
                    self.quality = quality;
                    self.restart_stream()?;
                }
            }
            ControlMessage::SetTargetFps { fps } => {
                let fps = valid_target_fps(fps);
                if fps != self.target_fps {
                    self.target_fps = fps;
                    self.restart_stream()?;
                }
            }
            ControlMessage::SetBitrateLimit { mbps } => {
                let most = *BITRATE_LIMITS.last().unwrap_or(&AUTO_BITRATE);
                let kbps = (mbps != AUTO_BITRATE).then(|| mbps.min(most) * 1_000);
                if kbps != self.max_kbps {
                    self.max_kbps = kbps;
                    self.restart_stream()?;
                }
            }
            ControlMessage::SetPreferredResolution { width, height } if !self.remote_control => {
                self.preferred_resolution = (width > 0 && height > 0).then_some((width, height));
                self.follow_displays()?;
            }
            ControlMessage::SetMediaTransport { transport } => {
                if transport == MediaTransport::Tcp {
                    self.detach_quic()?;
                }
            }
            ControlMessage::SetInputMode { mode } => {
                if mode != self.mode {
                    self.release_all();
                    self.mode = mode;
                }
            }
            ControlMessage::InputEvent { event } => self.input(event),
            ControlMessage::ClipboardUpdate {
                sequence,
                content_hash,
                content,
            } => {
                let actual = hash(&content);
                if actual != content_hash {
                    return Err("a clipboard update does not match its hash".into());
                }
                if self.allowed.borrow().clipboard
                    && self.clipboard_sequence.is_none_or(|last| sequence > last)
                {
                    self.clipboard_sequence = Some(sequence);
                    if self.clipboard_hash.replace(actual) != Some(actual) {
                        self.host.backend.set_clipboard(content);
                    }
                }
            }
            ControlMessage::SendSas => {
                if self.allowed.borrow().input {
                    self.host.backend.send_sas();
                }
            }
            ControlMessage::HostAction { action } => {
                if self.allowed.borrow().input {
                    self.host.backend.host_action(action);
                }
            }
            ControlMessage::WakeDisplay => self.host.backend.wake_display(),
            ControlMessage::SetKeepHostAwake { enabled } => {
                self.keep_awake = enabled.then(KeepAwakeGuard::acquire);
            }
            ControlMessage::SetPrivacyScreen { enabled: false } => self.privacy_screen = None,
            ControlMessage::SetPrivacyScreen { enabled: true } => {
                if self.allowed.borrow().input && self.privacy_screen.is_none() {
                    self.cover_displays();
                }
            }
            ControlMessage::SetHostAudioMute { muted } => self.host.backend.set_audio_muted(muted),
            ControlMessage::SetShowHostCursor { show } => {
                self.show_cursor = show;
                if let (Some(stream), Some(display)) = (&self.stream, &self.active) {
                    // A stream that has failed is started again with this by `tick`.
                    let _ = stream.show.send(Show {
                        display: display.clone(),
                        generation: self.generation.load(Ordering::Relaxed),
                        cursor: show,
                        codec: self.codec,
                        quality: self.quality,
                        fps: self.fps(display),
                        max_kbps: self.max_kbps,
                    });
                }
            }
            // Handshake messages that come too late, and those only a host sends.
            _ => log::debug!("ignored an unexpected message"),
        }
        Ok(())
    }

    /// Passes on the input that the host's user and the current mode allow.
    fn input(&self, mut event: InputEvent) {
        if !self.allowed.borrow().input {
            return;
        }
        let allowed = match &mut event {
            InputEvent::MouseMoveAbs { x, y, display_gen } => {
                (*x, *y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
                self.mode == InputMode::Desktop
                    && *display_gen == self.generation.load(Ordering::Relaxed)
            }
            InputEvent::KeySym { .. } | InputEvent::TextInput { .. } => {
                self.mode == InputMode::Desktop
            }
            // Without a picture there is no position to point at, but still text to type.
            InputEvent::MouseMoveRel { .. } => self.mode == InputMode::Game || self.remote_control,
            // In desktop mode they come from clients that capture all hotkeys.
            InputEvent::RawKey { .. }
            | InputEvent::MouseButton { .. }
            | InputEvent::MouseScroll { .. }
            | InputEvent::ReleaseAllKeys => true,
        };
        if allowed {
            self.host.backend.input(event, self.active.as_ref());
        }
    }

    fn play_mic(&mut self, pcm: &[u8]) {
        if !self.allowed.borrow().audio {
            return;
        }
        let now = Instant::now();
        if self.mic.is_none() {
            self.mic = self.host.backend.microphone().map(|play| (play, now));
        }
        if let Some((play, last)) = &mut self.mic {
            play(pcm);
            *last = now;
        }
    }

    fn gamepad(&mut self, index: u8, state: GamepadState) {
        if !self.allowed.borrow().input || index >= MAX_GAMEPADS {
            return;
        }
        if self.gamepads.is_none() {
            self.gamepads = Some(self.plug_gamepads());
        }
        if let Some(gamepads) = &self.gamepads {
            // Fails if there can be none, which has been logged.
            let _ = gamepads.send(GamepadInput::Update(index, state));
        }
    }

    /// Has a thread of its own, because plugging one in takes a while.
    fn plug_gamepads(&self) -> Sender<GamepadInput> {
        let backend = self.host.backend.clone();
        // Weak, because the writer finishes once the session has dropped its sender.
        let (route, out) = (self.route.subscribe(), self.out.downgrade());
        let on_rumble = Box::new(move |rumble| send_rumble(rumble, &route, &out));
        let (sender, inputs) = channel();
        tokio::task::spawn_blocking(move || {
            let mut injector = match backend.gamepads(on_rumble) {
                Ok(injector) => injector,
                Err(e) => return log::warn!("no gamepads: {e}"),
            };
            while let Ok(first) = inputs.recv() {
                // Only the newest of each, so that delay can't build up.
                let mut newest = [None; MAX_GAMEPADS as usize];
                for input in std::iter::once(first).chain(inputs.try_iter()) {
                    match input {
                        GamepadInput::Update(index, state) => {
                            newest[usize::from(index)] = Some(state);
                        }
                        GamepadInput::ReleaseAll => {
                            newest = Default::default();
                            injector.release_all();
                        }
                    }
                }
                for (index, state) in (0..).zip(newest) {
                    let Some(state) = state else { continue };
                    if let Err(e) = injector.update(index, state) {
                        log::debug!("gamepad {index}: {e}");
                    }
                }
            }
        });
        sender
    }

    fn release_all(&self) {
        // Also once input is no longer allowed.
        self.host
            .backend
            .input(InputEvent::ReleaseAllKeys, self.active.as_ref());
    }
}

enum GamepadInput {
    Update(u8, GamepadState),
    ReleaseAll,
}

/// Tells the client over QUIC if it can, and otherwise over the WebSocket.
fn send_rumble(
    rumble: RumbleEvent,
    route: &watch::Receiver<Route>,
    out: &mpsc::WeakSender<Message>,
) {
    let RumbleEvent {
        index,
        low_freq,
        high_freq,
    } = rumble;
    let mut buffer = BytesMut::new();
    BinaryFrame::GamepadRumble {
        index,
        low_freq,
        high_freq,
    }
    .encode(&mut buffer);
    let data = buffer.freeze();
    let quic = route.borrow().quic.clone();
    let sent = quic.is_some_and(|quic| quic.send_datagram(data.clone()).is_ok());
    // If this one got lost, the motors would never stop.
    let stop = (low_freq, high_freq) == (0, 0);
    if sent && !stop {
        return;
    }
    if let Some(out) = out.upgrade() {
        // Leaves room for control messages, without which the session would end.
        if stop || out.capacity() > out.max_capacity() / 2 {
            let _ = out.try_send(Message::Binary(data));
        }
    }
}

fn hash(content: &ClipboardContent) -> [u8; 32] {
    match content {
        ClipboardContent::Text(text) => content_sha256(text.as_bytes()),
        ClipboardContent::ImagePng(png) => content_sha256(png),
    }
}

/// Counts what is streamed and reports it about once a second.
struct Stats {
    since: Instant,
    frames: u32,
    bytes: usize,
    encoding: Duration,
}

impl Stats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            bytes: 0,
            encoding: Duration::ZERO,
        }
    }

    fn report(&mut self, codec: VideoCodec, out: &mpsc::WeakSender<Message>) {
        let elapsed = self.since.elapsed();
        if elapsed < STATS_INTERVAL {
            return;
        }
        let message = ControlMessage::StreamStats {
            fps: self.frames as f32 / elapsed.as_secs_f32(),
            bitrate_kbps: (self.bytes as f32 / 125.0 / elapsed.as_secs_f32()) as u32,
            encode_ms: self.encoding.as_secs_f32() * 1000.0 / self.frames.max(1) as f32,
            codec,
        };
        *self = Self::new();
        // Clients that read too slowly can do without.
        if let (Some(out), Ok(text)) = (out.upgrade(), json(&message)) {
            let _ = out.try_send(Message::Text(text.into()));
        }
    }
}

/// The newest picture that nobody has encoded yet, and what it is for. A picture that is still here
/// when the next one comes is dropped, so delay can't build up.
#[derive(Default)]
struct Mailbox {
    slot: Mutex<Slot>,
    changed: Condvar,
}

struct Picture {
    generation: u32,
    codec: VideoCodec,
    fps: u32,
    max_kbps: Option<u32>,
    frame: CapturedFrame,
}

#[derive(Default)]
struct Slot {
    newest: Option<Picture>,
    closed: bool,
}

impl Mailbox {
    fn put(&self, show: &Show, frame: CapturedFrame) {
        let picture = Picture {
            generation: show.generation,
            codec: show.codec,
            fps: show.fps,
            max_kbps: show.max_kbps,
            frame,
        };
        // The stale picture is dropped after the lock.
        let _stale = self.slot.lock().newest.replace(picture);
        self.changed.notify_one();
    }

    /// Takes the newest picture, waiting up to `limit` for one.
    fn take(&self, limit: Duration) -> Slot {
        let mut slot = self.slot.lock();
        if slot.newest.is_none() && !slot.closed {
            self.changed.wait_for(&mut slot, limit);
        }
        Slot {
            newest: slot.newest.take(),
            closed: slot.closed,
        }
    }
}

/// Tells the other thread of a stream to stop, however this one ends.
struct Close<'a>(&'a Mailbox);

impl Drop for Close<'_> {
    fn drop(&mut self) {
        self.0.slot.lock().closed = true;
        self.0.changed.notify_one();
    }
}

/// Streams what `shows` says until its sender is gone, starting with `show`. Encodes on this
/// thread, which must be in a Tokio runtime but not be one of its workers.
fn stream(
    backend: &dyn HostBackend,
    show: Show,
    shows: Receiver<Show>,
    video: &mpsc::Sender<BinaryFrame>,
    deliveries: &Deliveries,
    out: &mpsc::WeakSender<Message>,
) -> Result<(), String> {
    let mailbox = Mailbox::default();
    thread::scope(|scope| {
        let capture = thread::Builder::new()
            .name("iris-capture".into())
            .spawn_scoped(scope, || capture(backend, show, shows, &mailbox))
            .map_err(|e| format!("cannot start capturing: {e}"))?;
        let encoded = encode(&mailbox, video, deliveries, out, create_encoder);
        let captured = capture
            .join()
            .unwrap_or_else(|_| Err("capturing panicked".into()));
        encoded.and(captured)
    })
}

/// Puts what `shows` says in the mailbox, up to [`Show::fps`] times a second.
fn capture(
    backend: &dyn HostBackend,
    mut show: Show,
    shows: Receiver<Show>,
    mailbox: &Mailbox,
) -> Result<(), String> {
    let _close = Close(mailbox);
    let mut source = backend.open_display(&show.display)?;
    source.set_show_cursor(show.cursor);
    source.set_quality(show.quality)?;
    source.set_target_fps(show.fps);
    let mut last: Option<CapturedFrame> = None;
    let mut due = Instant::now();
    while !mailbox.slot.lock().closed {
        let mut next = None;
        loop {
            match shows.try_recv() {
                Ok(show) => next = Some(show),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if let Some(next) = next {
            if next.display != show.display {
                last = None;
                source.switch_display(&next.display)?;
            }
            if next.quality != show.quality {
                last = None;
                source.set_quality(next.quality)?;
            }
            if next.fps != show.fps {
                source.set_target_fps(next.fps);
            }
            if next.cursor != show.cursor {
                source.set_show_cursor(next.cursor);
            }
            show = next;
            // Its keyframe can't wait for a picture that may never change again.
            if let Some(last) = &last {
                mailbox.put(&show, last.clone());
            }
        }

        let Some(frame) = source.next_frame()? else {
            continue;
        };
        last = Some(frame.clone());
        mailbox.put(&show, frame);
        // Counts from when this picture was due, so that waiting for one now and then doesn't
        // lower the rate.
        let now = Instant::now();
        let frame_time = frame_time(show.fps);
        due = (due + frame_time).max(now);
        // Displays decide when the next picture comes. Without asking a little early, one that comes
        // early would wait here.
        let early = frame_time / 4;
        thread::sleep((due - now).saturating_sub(early));
    }
    Ok(())
}

/// Follows what the connection can carry. QUIC tells when pictures arrive. For the WebSocket, it goes
/// by how long the encoder has to wait until there is room for its next packet.
struct Bitrate {
    ceiling: u32,
    kbps: u32,
    /// Waits in a row that were too long.
    slow: u32,
    /// Pictures in a row that arrived too late.
    late: Vec<Delivery>,
    /// What the connection carried when it was last full.
    full: Option<u32>,
    /// Since when nothing was slow, and the bitrate didn't change.
    clear_since: Instant,
    /// What was sent before a change says nothing about it.
    settled_at: Instant,
}

impl Bitrate {
    const FLOOR: u32 = 2_000;
    /// Longer than this, and there is no time left to encode the next picture.
    //
    // shortcut: this and `CLEAR` are for 60 fps, scale them with the frame time if 120 fps falls
    // short on slow connections without lowering the bitrate.
    const SLOW: Duration = Duration::from_millis(12);
    const CLEAR: Duration = Duration::from_millis(4);
    /// One long wait may be a keyframe.
    const SLOW_WAITS: u32 = 3;
    const SETTLE: Duration = Duration::from_millis(250);
    const RAISE_AFTER: Duration = Duration::from_millis(2_500);
    /// A picture that is this late waited for others.
    const LATE: Duration = Duration::from_millis(25);
    const ON_TIME: Duration = Duration::from_millis(12);
    /// As long as this many pictures take at 60 fps, or the pauses of Wi-Fi would count.
    const LATE_FOR: Duration = Duration::from_millis(40);
    const RAISE_AFTER_ON_TIME: Duration = Duration::from_millis(500);

    /// Starts no higher than without a limit, because nobody knows yet what the connection can carry.
    fn new(width: u32, height: u32, fps: u32, limit: Option<u32>, now: Instant) -> Self {
        let automatic = Self::automatic(width, height, fps);
        let ceiling = limit.unwrap_or(automatic);
        Self {
            ceiling,
            kbps: automatic.min(ceiling),
            slow: 0,
            late: Vec::new(),
            full: None,
            clear_since: now,
            settled_at: now,
        }
    }

    /// Between the sizes that these are for, the nearest one counts. More than 60 pictures a second
    /// differ less from each other, so they need more, but not in proportion.
    fn automatic(width: u32, height: u32, fps: u32) -> u32 {
        let kbps = match width * height {
            0..=2_800_000 => 18_000,         // 1080p
            2_800_001..=5_500_000 => 25_000, // 1440p
            _ => 35_000,                     // 4K
        };
        (kbps as f32 * (fps.max(60) as f32 / 60.0).sqrt()) as u32
    }

    /// For pictures of another size or rate from now on. The connection stays the same.
    fn adapt(&mut self, width: u32, height: u32, fps: u32, limit: Option<u32>) {
        let automatic = Self::automatic(width, height, fps);
        if self.kbps == self.ceiling {
            self.kbps = self.kbps.max(automatic);
        }
        self.ceiling = limit.unwrap_or(automatic);
        self.kbps = self.kbps.min(self.ceiling);
    }

    /// Counts how long one packet had to wait for the WebSocket.
    fn waited(&mut self, wait: Duration, now: Instant) {
        if wait > Self::CLEAR {
            self.clear_since = now;
        }
        if wait <= Self::SLOW {
            self.slow = 0;
        } else if now >= self.settled_at {
            self.slow += 1;
        }
        if self.slow >= Self::SLOW_WAITS {
            self.change(self.kbps * 3 / 4, now);
        } else if now.duration_since(self.clear_since) >= Self::RAISE_AFTER {
            self.change(self.kbps * 23 / 20, now);
        }
    }

    /// Counts pictures that arrived over QUIC.
    fn delivered(&mut self, pictures: Vec<Delivery>, now: Instant) {
        for picture in pictures {
            if picture.late > Self::ON_TIME {
                self.clear_since = now;
            }
            if picture.late <= Self::LATE {
                self.late.clear();
            } else if now >= self.settled_at {
                self.late.push(picture);
            }
        }
        if let Some(carried) = self.carried() {
            self.late.clear();
            // Some of it is for the pictures that wait already.
            let kbps = carried / 20 * 17;
            // Otherwise it was only one big picture, or a pause.
            if kbps < self.kbps {
                self.full = Some(carried);
                self.change(kbps.clamp(self.kbps * 3 / 10, self.kbps * 19 / 20), now);
            }
        } else if now.duration_since(self.clear_since) >= Self::RAISE_AFTER_ON_TIME {
            // Slowly where it was full before, and faster again once that is no longer so.
            self.full = self.full.filter(|full| self.kbps < full / 5 * 6);
            let near = self.full.is_some_and(|full| self.kbps > full / 10 * 8);
            let percent = if near { 103 } else { 115 };
            self.change(self.kbps * percent / 100, now);
        }
    }

    /// The kilobits a second that got through while pictures were late, which is all there is.
    /// `None` while that is too short to tell.
    fn carried(&self) -> Option<u32> {
        let [first, .., last] = &self.late[..] else {
            return None;
        };
        let time = last.arrived - first.arrived;
        if time < Self::LATE_FOR {
            return None;
        }
        let bytes: usize = self.late[1..].iter().map(|p| p.bytes).sum();
        Some((bytes as f64 / 125.0 / time.as_secs_f64()) as u32)
    }

    fn change(&mut self, kbps: u32, now: Instant) {
        let kbps = kbps.max(Self::FLOOR).min(self.ceiling);
        if kbps != self.kbps {
            log::debug!("bitrate {} -> {kbps} kbit/s", self.kbps);
        }
        self.kbps = kbps;
        self.slow = 0;
        self.clear_since = now;
        self.settled_at = now + Self::SETTLE;
    }
}

/// Sends a picture that no longer changes a few more times. Motion leaves it blurry, and encoders add
/// what is missing only to pictures that they get.
#[derive(Default)]
struct Refinement {
    sent: u32,
    /// Packets in a row that had little to add.
    small: u32,
    /// Of the last one.
    encoding: Duration,
}

impl Refinement {
    /// Longer than between the pictures of a film, whose bits this would take.
    const STILL_FOR: Duration = Duration::from_millis(100);
    /// Two seconds at 60 fps, for slow connections.
    const MOST: u32 = 120;
    /// Encoders pause for a few after a big one.
    const SMALL_IN_A_ROW: u32 = 10;

    fn is_done(&self) -> bool {
        self.sent >= Self::MOST || self.small >= Self::SMALL_IN_A_ROW
    }

    /// How long to wait for a new picture first.
    fn pause(&self, frame_time: Duration) -> Duration {
        if self.sent == 0 || self.is_done() {
            return Self::STILL_FOR;
        }
        // Or a new picture would often have to wait for a slow encoder.
        frame_time.max(self.encoding * 4)
    }

    /// `even` is the size of packets that use the whole bitrate.
    fn sent(&mut self, bytes: usize, even: usize, encoding: Duration) {
        self.sent += 1;
        self.small = if bytes < even / 4 { self.small + 1 } else { 0 };
        self.encoding = encoding;
    }
}

type NewEncoder = fn(&EncoderConfig, &FrameFormat) -> Result<Box<dyn VideoEncoder>, String>;

/// Encodes and sends the pictures from the mailbox until it is closed.
fn encode(
    mailbox: &Mailbox,
    video: &mpsc::Sender<BinaryFrame>,
    deliveries: &Deliveries,
    out: &mpsc::WeakSender<Message>,
    new_encoder: NewEncoder,
) -> Result<(), String> {
    let _close = Close(mailbox);
    let runtime = Handle::current();
    let mut encoder: Option<(Box<dyn VideoEncoder>, EncoderConfig)> = None;
    let mut bitrate: Option<Bitrate> = None;
    // The capturing thread keeps it too, until there is a new one.
    let mut current: Option<Picture> = None;
    // Once the packet of `current` is there.
    let mut refinement: Option<Refinement> = None;
    let mut last_generation = None;
    let mut fps = BASE_FPS;
    // As asked for, and as encoded: H.264 also stands in for HEVC that failed.
    let mut wanted = VideoCodec::H264;
    let mut codec = wanted;
    // This generation still needs its keyframe.
    let mut starting = true;
    let mut stats = Stats::new();
    loop {
        stats.report(codec, out);
        // Before taking a picture, so that a slow connection skips pictures that aren't encoded
        // yet. Without one that is, the client couldn't decode those after it.
        let waiting = Instant::now();
        let Ok(room) = runtime.block_on(video.reserve()) else {
            return Ok(());
        };
        let waited = waiting.elapsed();
        let pause = refinement
            .as_ref()
            .map_or(frame_time(fps), |r| r.pause(frame_time(fps)));
        let slot = mailbox.take(pause);
        if slot.closed {
            return Ok(());
        }
        if let Some(newest) = slot.newest {
            if last_generation
                .replace(newest.generation)
                .is_some_and(|old| old != newest.generation)
            {
                if let Some((encoder, _)) = &mut encoder {
                    encoder.request_keyframe();
                }
                starting = true;
            }
            if newest.codec != wanted {
                wanted = newest.codec;
                codec = wanted;
            }
            fps = newest.fps;
            current = Some(newest);
            refinement = None;
        }
        if refinement.as_ref().is_some_and(Refinement::is_done) {
            continue;
        }
        // Without a new one, `current` goes again if the encoder dropped it or owes the keyframe, and
        // to make it sharp.
        let Some(Picture {
            generation,
            frame,
            max_kbps,
            ..
        }) = &current
        else {
            continue;
        };

        let now = Instant::now();
        let (width, height, limit) = (frame.width, frame.height, *max_kbps);
        let bitrate = bitrate.get_or_insert_with(|| Bitrate::new(width, height, fps, limit, now));
        bitrate.adapt(width, height, fps, limit);
        // Only with a picture to send: an idle connection says nothing about what it can carry.
        match deliveries.take() {
            Some(pictures) => bitrate.delivered(pictures, now),
            None => bitrate.waited(waited, now),
        }
        let config = EncoderConfig {
            codec,
            width: frame.width,
            height: frame.height,
            fps,
            max_kbps: bitrate.kbps,
            min_kbps: MIN_KBPS,
        };
        let planes: Vec<Plane> = frame
            .planes
            .iter()
            .map(|p| Plane {
                data: &p.data,
                stride: p.stride,
            })
            .collect();
        let frame = Frame {
            format: frame.format.clone(),
            planes: &planes,
            // Each time later than the last, but never than now.
            timestamp_us: frame.timestamp_us
                + refinement.as_ref().map_or(0, |r| u64::from(r.sent) + 1)
                    * frame_time(fps).as_micros() as u64,
        };
        let even = config.max_kbps as usize * 125 / fps as usize;
        let mut encoding = Duration::ZERO;
        let encoded =
            prepare(&mut encoder, new_encoder, config, &frame.format).and_then(|encoder| {
                let began = Instant::now();
                let packet = encoder.encode(&frame);
                encoding = began.elapsed();
                packet
            });
        let packet = match encoded {
            Err(e) if codec == VideoCodec::Hevc => {
                log::warn!("cannot encode HEVC, so H.264 it is: {e}");
                codec = VideoCodec::H264;
                encoder = None;
                // This picture goes again, as a keyframe.
                starting = true;
                continue;
            }
            packet => packet?,
        };
        // While starting, a packet that isn't a keyframe belongs to the display before.
        if let Some(packet) = packet.filter(|p| p.is_keyframe || !starting) {
            starting = false;
            stats.bytes += packet.data.len();
            match &mut refinement {
                Some(refinement) => refinement.sent(packet.data.len(), even, encoding),
                None => {
                    stats.frames += 1;
                    stats.encoding += encoding;
                    refinement = Some(Refinement::default());
                }
            }
            room.send(BinaryFrame::Video {
                keyframe: packet.is_keyframe,
                codec,
                timestamp_us: packet.timestamp_us,
                display_gen: *generation,
                data: packet.data,
            });
        }
    }
}

/// The encoder, set up for `config`. It is made or changed first if need be.
fn prepare<'a>(
    encoder: &'a mut Option<(Box<dyn VideoEncoder>, EncoderConfig)>,
    new_encoder: NewEncoder,
    config: EncoderConfig,
    first: &FrameFormat,
) -> Result<&'a mut Box<dyn VideoEncoder>, String> {
    Ok(match encoder {
        Some((encoder, old)) => {
            if *old != config {
                encoder.reconfigure(&config)?;
                *old = config;
            }
            encoder
        }
        none => &mut none.insert((new_encoder(&config, first)?, config)).0,
    })
}

#[cfg(test)]
mod tests {
    use iris_voxl::encoder_trait::{EncodedPacket, StubEncoder};

    use super::*;
    use crate::CapturedPlane;

    /// Counts `waits` of `ms` each, a frame apart, and returns the bitrates they led to.
    fn after(bitrate: &mut Bitrate, now: &mut Instant, waits: u32, ms: u64) -> Vec<u32> {
        let mut seen = vec![bitrate.kbps];
        for _ in 0..waits {
            *now += frame_time(60).max(Duration::from_millis(ms));
            bitrate.waited(Duration::from_millis(ms), *now);
            seen.push(bitrate.kbps);
        }
        seen.dedup();
        seen
    }

    #[test]
    fn bitrate_falls_with_a_slow_connection_and_recovers() {
        let mut now = Instant::now();
        let mut bitrate = Bitrate::new(1920, 1080, 60, None, now);
        assert_eq!(after(&mut bitrate, &mut now, 2, 30), [18_000]);
        assert_eq!(after(&mut bitrate, &mut now, 1, 30), [18_000, 13_500]);
        // What was already on its way doesn't lower it again.
        assert_eq!(after(&mut bitrate, &mut now, 8, 30), [13_500]);
        let falling = after(&mut bitrate, &mut now, 1000, 30);
        assert_eq!(falling[..3], [13_500, 10_125, 7_593]);
        assert_eq!(falling.last(), Some(&Bitrate::FLOOR));

        // Two seconds are not enough to raise it, three are.
        assert_eq!(after(&mut bitrate, &mut now, 120, 0), [2_000]);
        assert_eq!(after(&mut bitrate, &mut now, 60, 0), [2_000, 2_300]);
        let rising = after(&mut bitrate, &mut now, 5000, 0);
        assert!(
            rising.windows(2).all(|w| w[1] <= w[0] * 23 / 20),
            "{rising:?}"
        );
        assert_eq!(rising.last(), Some(&18_000));
    }

    #[test]
    fn bitrate_ignores_single_waits_and_stays_while_waits_are_middling() {
        let mut now = Instant::now();
        let mut bitrate = Bitrate::new(1920, 1080, 60, None, now);
        for _ in 0..200 {
            after(&mut bitrate, &mut now, 2, 100);
            after(&mut bitrate, &mut now, 1, 0);
        }
        assert_eq!(bitrate.kbps, 18_000);
        after(&mut bitrate, &mut now, 3, 100);
        assert_eq!(after(&mut bitrate, &mut now, 1000, 8), [13_500]);
    }

    #[test]
    fn bitrate_goes_by_the_size_of_the_picture() {
        let mut now = Instant::now();
        let mut bitrate = Bitrate::new(1080, 1920, 60, None, now);
        assert_eq!(bitrate.kbps, 18_000);
        bitrate.adapt(2560, 1440, 60, None);
        assert_eq!(bitrate.kbps, 25_000);
        // A slow connection doesn't get faster with another display.
        after(&mut bitrate, &mut now, 3, 100);
        bitrate.adapt(3840, 2160, 60, None);
        assert_eq!((bitrate.kbps, bitrate.ceiling), (18_750, 35_000));
        bitrate.adapt(1920, 1080, 60, None);
        assert_eq!(bitrate.kbps, 18_000);
    }

    #[test]
    fn bitrate_grows_less_than_the_frame_rate() {
        let mut bitrate = Bitrate::new(1920, 1080, 60, None, Instant::now());
        for (fps, kbps) in [(30, 18_000), (90, 22_045), (120, 25_455), (60, 18_000)] {
            bitrate.adapt(1920, 1080, fps, None);
            assert_eq!((bitrate.kbps, bitrate.ceiling), (kbps, kbps), "{fps} fps");
        }
    }

    #[test]
    fn a_higher_limit_is_reached_step_by_step_and_a_lower_one_at_once() {
        let mut now = Instant::now();
        let limit = Some(50_000);
        let mut bitrate = Bitrate::new(1920, 1080, 60, limit, now);
        assert_eq!(bitrate.kbps, 18_000);
        let rising = after(&mut bitrate, &mut now, 5000, 0);
        assert_eq!((rising[1], rising.last()), (20_700, Some(&50_000)));
        bitrate.adapt(3840, 2160, 120, limit);
        assert_eq!(bitrate.kbps, 50_000);
        bitrate.adapt(1920, 1080, 60, Some(5_000));
        assert_eq!(bitrate.kbps, 5_000);
        bitrate.adapt(1920, 1080, 60, None);
        assert_eq!(bitrate.kbps, 18_000);
    }

    /// Has a new picture whenever it is asked.
    struct BusyBackend;

    struct BusySource;

    impl HostBackend for BusyBackend {
        fn open_display(&self, _: &DisplayInfo) -> Result<Box<dyn crate::FrameSource>, String> {
            Ok(Box::new(BusySource))
        }
    }

    impl crate::FrameSource for BusySource {
        fn next_frame(&mut self) -> Result<Option<CapturedFrame>, String> {
            Ok(Some(CapturedFrame {
                format: FrameFormat::Bgra,
                width: 2,
                height: 2,
                planes: Vec::new(),
                timestamp_us: 0,
            }))
        }

        fn switch_display(&mut self, _: &DisplayInfo) -> Result<(), String> {
            Ok(())
        }
    }

    /// Only the upper limit, because a busy machine can be slower.
    #[test]
    fn captures_no_faster_than_asked_and_changes_on_the_way() {
        const LENGTH: Duration = Duration::from_millis(500);
        let mailbox = Mailbox::default();
        let (sender, shows) = channel();
        let at = |generation, fps| Show {
            fps,
            ..show(generation, VideoCodec::H264)
        };
        let pictures = thread::scope(|scope| {
            scope.spawn(|| capture(&BusyBackend, at(1, 120), shows, &mailbox).unwrap());
            let _close = Close(&mailbox);
            let count = |generation| {
                let (began, mut count) = (Instant::now(), 0);
                while began.elapsed() < LENGTH {
                    let newest = mailbox.take(LENGTH).newest;
                    count += u32::from(newest.is_some_and(|p| p.generation == generation));
                }
                count
            };
            let fast = count(1);
            sender.send(at(2, 30)).unwrap();
            (fast, count(2))
        });
        // 60 and 15, and a few for the start and the picture that goes again.
        assert!(pictures.0 <= 63 && pictures.1 <= 18, "{pictures:?}");
        assert!(pictures.0 > pictures.1, "{pictures:?}");
    }

    pub(super) fn show(generation: u32, codec: VideoCodec) -> Show {
        let display = DisplayInfo {
            id: String::new(),
            name: String::new(),
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            scale_factor: 1.0,
            is_primary: true,
        };
        Show {
            display,
            generation,
            cursor: false,
            codec,
            quality: StreamQuality::default(),
            fps: BASE_FPS,
            max_kbps: None,
        }
    }

    /// Opens for HEVC, and then fails for each picture.
    struct BrokenHevc;

    impl VideoEncoder for BrokenHevc {
        fn encode(&mut self, _: &Frame) -> Result<Option<EncodedPacket>, String> {
            Err("broken".into())
        }

        fn request_keyframe(&mut self) {}

        fn reconfigure(&mut self, _: &EncoderConfig) -> Result<(), String> {
            Ok(())
        }
    }

    /// What is sent for two pictures: one in H.264, and one after the client asked for HEVC.
    fn sent_with(new_encoder: NewEncoder, codecs: [VideoCodec; 2]) -> Vec<(bool, VideoCodec, u32)> {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mailbox = Mailbox::default();
        let (video, mut frames) = mpsc::channel(2);
        let out = mpsc::channel(1).0.downgrade();
        thread::scope(|scope| {
            scope.spawn(|| {
                let _entered = runtime.enter();
                encode(&mailbox, &video, &Deliveries::default(), &out, new_encoder).unwrap();
            });
            let _close = Close(&mailbox);
            let mut sent = Vec::new();
            for (generation, codec) in (1..).zip(codecs) {
                let plane = |stride| CapturedPlane {
                    data: vec![128; stride * stride].into(),
                    stride,
                };
                let frame = CapturedFrame {
                    format: FrameFormat::I420,
                    width: 2,
                    height: 2,
                    planes: vec![plane(2), plane(1), plane(1)],
                    timestamp_us: 1,
                };
                mailbox.put(&show(generation, codec), frame);
                sent.push(loop {
                    let Some(BinaryFrame::Video {
                        keyframe,
                        codec,
                        display_gen,
                        ..
                    }) = frames.blocking_recv()
                    else {
                        panic!("no video");
                    };
                    // On a busy machine, the one before may be sent again meanwhile.
                    if display_gen == generation {
                        break (keyframe, codec, display_gen);
                    }
                });
            }
            sent
        })
    }

    #[test]
    fn h264_stands_in_for_hevc_that_fails() {
        let (h264, hevc) = (VideoCodec::H264, VideoCodec::Hevc);
        let stub: NewEncoder = |config, _| Ok(Box::new(StubEncoder::new(config)?));
        // The stub refuses HEVC when it is opened, and when it is reconfigured.
        assert_eq!(sent_with(stub, [hevc, hevc])[0], (true, h264, 1));
        let sent = sent_with(stub, [h264, hevc]);
        assert_eq!(sent, [(true, h264, 1), (true, h264, 2)]);

        let breaks: NewEncoder = |config, _| match config.codec {
            VideoCodec::Hevc => Ok(Box::new(BrokenHevc)),
            _ => Ok(Box::new(StubEncoder::new(config)?)),
        };
        let sent = sent_with(breaks, [hevc, hevc]);
        assert_eq!(sent, [(true, h264, 1), (true, h264, 2)]);
    }

    #[test]
    fn still_pictures_are_sent_until_there_is_little_to_add() {
        let mut refinement = Refinement::default();
        let (frame_time, quick) = (frame_time(60), Duration::from_millis(3));
        assert_eq!(refinement.pause(frame_time), Refinement::STILL_FOR);
        for _ in 0..30 {
            refinement.sent(40_000, 40_000, quick);
        }
        assert_eq!(refinement.pause(frame_time), frame_time);
        // A pause of the encoder is not the end.
        for bytes in [0, 0, 0, 40_000] {
            refinement.sent(bytes, 40_000, quick);
        }
        assert_eq!((refinement.small, refinement.is_done()), (0, false));
        refinement.sent(40_000, 40_000, frame_time);
        assert_eq!(refinement.pause(frame_time), frame_time * 4);
        for _ in 0..Refinement::SMALL_IN_A_ROW {
            assert!(!refinement.is_done());
            refinement.sent(100, 40_000, quick);
        }
        assert!(refinement.is_done());
        // One that never gets there ends as well.
        let mut endless = Refinement::default();
        for _ in 0..Refinement::MOST {
            assert!(!endless.is_done());
            endless.sent(40_000, 40_000, quick);
        }
        assert!(endless.is_done());
    }

    #[test]
    fn mailbox_keeps_only_the_newest_picture() {
        let mailbox = Mailbox::default();
        let long = Duration::from_secs(60);
        for timestamp_us in 1..=3 {
            let frame = CapturedFrame {
                format: FrameFormat::Bgra,
                width: 2,
                height: 2,
                planes: Vec::new(),
                timestamp_us,
            };
            mailbox.put(&show(7, VideoCodec::H264), frame);
        }
        let newest = mailbox.take(long).newest.unwrap();
        assert_eq!((newest.generation, newest.frame.timestamp_us), (7, 3));
        assert!(mailbox.take(Duration::ZERO).newest.is_none());
        // Wakes a thread that waits.
        thread::scope(|scope| {
            scope.spawn(|| drop(Close(&mailbox)));
            assert!(mailbox.take(long).closed);
        });
    }
}

#[cfg(test)]
mod link_tests;

#[cfg(all(test, windows))]
mod live_tests {
    use windows::{
        core::w,
        Win32::{
            Foundation::RECT,
            Graphics::Gdi::{GetDC, PatBlt, ReleaseDC, BLACKNESS, WHITENESS},
            UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, GetClientRect, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
            },
        },
    };

    use super::*;
    use crate::LiveHostBackend;

    /// Scrolls stripes through a window on `display` until `stop` is dropped.
    fn scroll(display: &DisplayInfo, stop: Receiver<()>) {
        unsafe {
            let window = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                w!("STATIC"),
                None,
                WS_POPUP | WS_VISIBLE,
                display.x,
                display.y,
                display.width as i32 / 2,
                display.height as i32 / 2,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let mut area = RECT::default();
            GetClientRect(window, &mut area).unwrap();
            let dc = GetDC(Some(window));
            let mut offset = 0;
            while stop.try_recv() == Err(TryRecvError::Empty) {
                for y in 0..area.bottom {
                    let light = (y + offset) / 12 % 2 == 0;
                    let _ = PatBlt(
                        dc,
                        0,
                        y,
                        area.right,
                        1,
                        if light { WHITENESS } else { BLACKNESS },
                    );
                }
                offset += 5;
                thread::sleep(Duration::from_millis(5));
            }
            ReleaseDC(Some(window), dc);
            DestroyWindow(window).unwrap();
        }
    }

    /// The windows features this needs beyond the crate's own come with iris-voxl.
    #[test]
    #[ignore = "measures this machine, on a desktop that is not locked: use --release --nocapture"]
    fn streams_a_scrolling_desktop_at_60_fps() {
        const LENGTH: Duration = Duration::from_secs(3);
        let backend = LiveHostBackend::default();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for display in backend.displays().unwrap() {
            let (stop, stopped) = channel();
            let (video, mut frames) = mpsc::channel(2);
            let (out, mut stats) = mpsc::channel(64);
            let (_show, shows) = channel();
            thread::scope(|scope| {
                scope.spawn(|| scroll(&display, stopped));
                let show = Show {
                    display: display.clone(),
                    generation: 1,
                    cursor: false,
                    codec: VideoCodec::H264,
                    quality: StreamQuality::default(),
                    fps: BASE_FPS,
                    max_kbps: None,
                };
                let (backend, out) = (&backend, out.downgrade());
                let runtime = runtime.handle();
                scope.spawn(move || {
                    let _entered = runtime.enter();
                    stream(backend, show, shows, &video, &Deliveries::default(), &out).unwrap()
                });
                frames.blocking_recv().unwrap();
                let began = Instant::now();
                let mut count = 0;
                while began.elapsed() < LENGTH {
                    frames.blocking_recv().unwrap();
                    count += 1;
                }
                let fps = count as f64 / began.elapsed().as_secs_f64();
                // Ends the stream, and the scrolling.
                drop((frames, stop));
                println!("{}: {fps:.1} fps", display.id);
                while let Ok(Message::Text(text)) = stats.try_recv() {
                    println!("  {text}");
                }
                assert!(fps >= 55.0, "{fps:.1} fps");
            });
        }
    }
}
