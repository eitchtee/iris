//! One client's WebSocket: the handshake, then control messages, input and video.
//! `docs/PROTOCOL.md` is the specification.

use std::{
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use axum::extract::ws::{Message, WebSocket};
use base64::{prelude::BASE64_URL_SAFE_NO_PAD, Engine};
use bytes::BytesMut;
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use iris_proto::{
    auth::{content_sha256, verify_challenge, DeviceId},
    frame::BinaryFrame,
    protocol::{
        AuthStatus, Capabilities, ClientHello, ControlMessage, DisplayInfo, FollowMode, InputEvent,
        InputMode, ServerHello, PROTOCOL_VERSION,
    },
};
use iris_voxl::encoder_trait::{create_encoder, EncoderConfig, Frame, Plane, VideoEncoder};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{interval, timeout},
};

use crate::{
    clean_name,
    server::{Host, Live},
    HostBackend, PairingPrompt,
};

/// For each step of the handshake that a program answers.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// For each step that a person answers.
const PERSON_TIMEOUT: Duration = Duration::from_secs(120);
const PING_INTERVAL: Duration = Duration::from_secs(5);
/// Clients answer pings, so one that is silent for this long is gone.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(20);
/// How often displays, the followed display and the pairing are checked.
const TICK: Duration = Duration::from_millis(500);
const STREAM_RETRY: Duration = Duration::from_secs(2);

const FPS: u32 = 60;
const MAX_KBPS: u32 = 20_000;
const MIN_KBPS: u32 = 500;

/// Why a session ended, for the log.
type Ended = String;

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
    let why = serve(host, socket, client.public_key).await;
    log::info!("{name} ({id}) disconnected: {why}");
}

fn json(message: &ControlMessage) -> Result<String, Ended> {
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
            | Capabilities::FILE_TRANSFER,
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
    };
    if let Err(e) = verify_challenge(&client.public_key, &host_key, &nonce, &signature) {
        send(socket, &rejected).await?;
        return Err(e.to_string());
    }
    if host.trust.is_trusted(&client.public_key) {
        return Ok(client);
    }

    let required = ControlMessage::AuthResult {
        status: AuthStatus::PairingRequired,
    };
    send(socket, &required).await?;
    expect(socket, PERSON_TIMEOUT, |m| {
        matches!(m, ControlMessage::PairRequest).then_some(())
    })
    .await?;
    let paired = pair(host, socket, &client).await;
    let accepted = paired.is_ok();
    send(socket, &ControlMessage::PairDecision { accepted }).await?;
    if !accepted {
        send(socket, &rejected).await?;
    }
    paired.map(|()| client)
}

/// Asks the host's user about a client and remembers a yes.
async fn pair(host: &Host, socket: &mut WebSocket, client: &ClientHello) -> Result<(), Ended> {
    let (responder, answer) = oneshot::channel();
    let name = clean_name(&client.device_name);
    let prompt = PairingPrompt {
        device_id: DeviceId::from_public_key(&client.public_key).to_string(),
        device_name: name.clone(),
        public_key: client.public_key,
        responder,
    };
    host.pairing
        .try_send(prompt)
        .map_err(|_| "nobody can answer the pairing request")?;
    let accepted = tokio::select! {
        answer = answer => answer.unwrap_or(false),
        // Takes no message, so it returns only when the time is up or the client leaves.
        gone = expect(socket, PERSON_TIMEOUT, |_| None::<()>) => return gone,
    };
    if !accepted {
        return Err("pairing declined".into());
    }
    host.trust
        .add_trusted(&client.public_key, &name)
        .map_err(|e| {
            log::error!("cannot save the pairing: {e}");
            e.to_string()
        })
}

async fn serve(host: Arc<Host>, socket: WebSocket, client_key: [u8; 32]) -> Ended {
    let (sink, mut incoming) = socket.split();
    // A client that doesn't even read this many replies is not worth keeping.
    let (out, out_rx) = mpsc::channel(64);
    // Short, so that a slow connection delays capture instead of piling up old frames.
    let (video, video_rx) = mpsc::channel(2);
    let generation = Arc::new(AtomicU32::new(0));
    let writer = tokio::spawn(write(sink, out_rx, video_rx, generation.clone()));

    let mut session = Session::new(host.clone(), client_key, out, video, generation);
    let why: Result<(), Ended> = async {
        session.start()?;
        let mut tick = interval(TICK);
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                _ = host.cancel.cancelled() => return Err("the host is stopping".into()),
                _ = tick.tick() => {
                    if heard.elapsed() > SILENCE_TIMEOUT {
                        return Err("the connection was lost".into());
                    }
                    session.tick()?;
                }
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

/// Sends control messages before video, so that a `display_changed` precedes its frames.
async fn write(
    mut sink: SplitSink<WebSocket, Message>,
    mut out: mpsc::Receiver<String>,
    mut video: mpsc::Receiver<BinaryFrame>,
    generation: Arc<AtomicU32>,
) {
    let mut ping = interval(PING_INTERVAL);
    let mut buffer = BytesMut::new();
    loop {
        let message = tokio::select! {
            biased;
            text = out.recv() => match text {
                Some(text) => Message::Text(text.into()),
                None => break,
            },
            _ = ping.tick() => Message::Ping(Default::default()),
            Some(frame) = video.recv() => {
                // Left over from the display before a switch.
                if matches!(frame, BinaryFrame::Video { display_gen, .. }
                    if display_gen != generation.load(Ordering::Relaxed))
                {
                    continue;
                }
                frame.encode(&mut buffer);
                Message::Binary(buffer.split().freeze())
            }
        };
        if sink.send(message).await.is_err() {
            return;
        }
    }
    let _ = sink.close().await;
}

struct Session {
    host: Arc<Host>,
    client_key: [u8; 32],
    token: String,
    out: mpsc::Sender<String>,
    video: mpsc::Sender<BinaryFrame>,
    /// `display_gen` of the current stream. A stream stops once this moves on.
    generation: Arc<AtomicU32>,
    displays: Vec<DisplayInfo>,
    active: Option<DisplayInfo>,
    stream: Option<(JoinHandle<()>, Instant)>,
    follow: FollowMode,
    /// Where `follow` last pointed. The stream moves only when this changes.
    followed: Option<String>,
    mode: InputMode,
    clipboard_sequence: Option<u64>,
    clipboard_hash: Option<[u8; 32]>,
}

/// Cleans up however the session ends.
impl Drop for Session {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.release_all();
        let hash = content_sha256(self.token.as_bytes());
        self.host.live.lock().retain(|l| l.token_hash != hash);
    }
}

impl Session {
    fn new(
        host: Arc<Host>,
        client_key: [u8; 32],
        out: mpsc::Sender<String>,
        video: mpsc::Sender<BinaryFrame>,
        generation: Arc<AtomicU32>,
    ) -> Self {
        let token = BASE64_URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        host.live.lock().push(Live {
            token_hash: content_sha256(token.as_bytes()),
            display_id: None,
        });
        Self {
            host,
            client_key,
            token,
            out,
            video,
            generation,
            displays: Vec::new(),
            active: None,
            stream: None,
            follow: FollowMode::Off,
            followed: None,
            mode: InputMode::Desktop,
            clipboard_sequence: None,
            clipboard_hash: None,
        }
    }

    fn send_text(&self, text: String) -> Result<(), Ended> {
        self.out
            .try_send(text)
            .map_err(|_| "the client stopped reading".into())
    }

    fn send(&self, message: &ControlMessage) -> Result<(), Ended> {
        self.send_text(json(message)?)
    }

    fn start(&mut self) -> Result<(), Ended> {
        // The token for file transfers rides along as an extra field, which clients that
        // don't know it ignore. It works for as long as this session lasts.
        let accepted = ControlMessage::AuthResult {
            status: AuthStatus::Accepted,
        };
        let mut accepted = serde_json::to_value(accepted).map_err(|e| e.to_string())?;
        accepted["session_token"] = self.token.as_str().into();
        self.send_text(accepted.to_string())?;

        self.displays = self.host.backend.displays().unwrap_or_else(|e| {
            log::warn!("cannot list the displays: {e}");
            Vec::new()
        });
        self.send_displays()?;
        self.restart_stream()
    }

    fn send_displays(&self) -> Result<(), Ended> {
        self.send(&ControlMessage::DisplayList {
            displays: self.displays.clone(),
        })
    }

    fn tick(&mut self) -> Result<(), Ended> {
        if !self.host.trust.is_trusted(&self.client_key) {
            return Err("unpaired".into());
        }

        // Displays often can't be listed for a moment while they are being rearranged.
        if let Ok(displays) = self.host.backend.displays() {
            if displays != self.displays {
                self.displays = displays;
                self.send_displays()?;
                if !self
                    .active
                    .as_ref()
                    .is_some_and(|a| self.displays.contains(a))
                {
                    self.restart_stream()?;
                }
            }
        }

        if self.follow != FollowMode::Off {
            let target = self.host.backend.followed_display(self.follow);
            if target.is_some() && target != self.followed {
                if let Some(id) = &target {
                    self.select(id)?;
                }
                self.followed = target;
            }
        }

        // It failed, or the picture changed size.
        let stopped = self
            .stream
            .as_ref()
            .is_some_and(|(task, since)| task.is_finished() && since.elapsed() > STREAM_RETRY);
        if stopped {
            self.restart_stream()?;
        }
        Ok(())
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
        // Also makes the previous stream stop.
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        self.stream = None;
        self.active = display.clone();
        let hash = content_sha256(self.token.as_bytes());
        for live in self.host.live.lock().iter_mut() {
            if live.token_hash == hash {
                live.display_id = display.as_ref().map(|d| d.id.clone());
            }
        }
        let Some(display) = display else {
            return Ok(());
        };
        self.send(&ControlMessage::DisplayChanged {
            display: display.clone(),
        })?;
        let backend = self.host.backend.clone();
        let current = self.generation.clone();
        let video = self.video.clone();
        let task = tokio::task::spawn_blocking(move || {
            if let Err(e) = capture(&*backend, &display, generation, &current, &video) {
                log::warn!("streaming {}: {e}", display.name);
            }
        });
        self.stream = Some((task, Instant::now()));
        Ok(())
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
                    BinaryFrame::Mic { .. }
                    | BinaryFrame::Video { .. }
                    | BinaryFrame::Audio { .. } => {}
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
            ControlMessage::SelectDisplay { display_id } => self.select(&display_id)?,
            ControlMessage::SetFollowMode { mode } => {
                self.follow = mode;
                self.followed = None;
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
                use iris_proto::protocol::ClipboardContent::{ImagePng, Text};
                let actual = match &content {
                    Text(text) => content_sha256(text.as_bytes()),
                    ImagePng(png) => content_sha256(png),
                };
                if actual != content_hash {
                    return Err("a clipboard update does not match its hash".into());
                }
                if self.clipboard_sequence.is_none_or(|last| sequence > last) {
                    self.clipboard_sequence = Some(sequence);
                    if self.clipboard_hash.replace(actual) != Some(actual) {
                        self.host.backend.set_clipboard(content);
                    }
                }
            }
            ControlMessage::SendSas => self.host.backend.send_sas(),
            ControlMessage::WakeDisplay => self.host.backend.wake_display(),
            // Handshake messages that come too late, and those only a host sends.
            _ => log::debug!("ignored an unexpected message"),
        }
        Ok(())
    }

    /// Passes on the input that the current mode allows.
    fn input(&self, mut event: InputEvent) {
        let allowed = match &mut event {
            InputEvent::MouseMoveAbs { x, y, display_gen } => {
                (*x, *y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
                self.mode == InputMode::Desktop
                    && *display_gen == self.generation.load(Ordering::Relaxed)
            }
            InputEvent::KeySym { .. } | InputEvent::TextInput { .. } => {
                self.mode == InputMode::Desktop
            }
            InputEvent::MouseMoveRel { .. } | InputEvent::RawKey { .. } => {
                self.mode == InputMode::Game
            }
            InputEvent::MouseButton { .. }
            | InputEvent::MouseScroll { .. }
            | InputEvent::ReleaseAllKeys => true,
        };
        if allowed {
            self.host.backend.input(event, self.active.as_ref());
        }
    }

    fn release_all(&self) {
        self.input(InputEvent::ReleaseAllKeys);
    }
}

/// Streams a display until `current` moves on from `generation` or the picture changes size.
fn capture(
    backend: &dyn HostBackend,
    display: &DisplayInfo,
    generation: u32,
    current: &AtomicU32,
    video: &mpsc::Sender<BinaryFrame>,
) -> Result<(), String> {
    let mut source = backend.open_display(display)?;
    let mut encoder: Option<(Box<dyn VideoEncoder>, (u32, u32))> = None;
    while current.load(Ordering::Relaxed) == generation {
        let Some(frame) = source.next_frame()? else {
            continue;
        };
        let size = (frame.width, frame.height);
        let encoder = match &mut encoder {
            Some((encoder, old)) if *old == size => encoder,
            Some(_) => return Ok(()),
            none => {
                let config = EncoderConfig {
                    width: frame.width,
                    height: frame.height,
                    fps: FPS,
                    max_kbps: MAX_KBPS,
                    min_kbps: MIN_KBPS,
                };
                &mut none.insert((create_encoder(&config)?, size)).0
            }
        };
        let planes: Vec<Plane> = frame
            .planes
            .iter()
            .map(|p| Plane {
                data: &p.data,
                stride: p.stride,
            })
            .collect();
        let packet = encoder.encode(&Frame {
            format: frame.format,
            planes: &planes,
            timestamp_us: frame.timestamp_us,
        })?;
        if let Some(packet) = packet {
            let sent = video.blocking_send(BinaryFrame::Video {
                keyframe: packet.is_keyframe,
                timestamp_us: packet.timestamp_us,
                display_gen: generation,
                data: packet.data,
            });
            if sent.is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}
