//! A client on this machine talking to a real host over TLS.

use std::{
    any::Any,
    collections::BTreeMap,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use iris_host::{
    control_ipc::{self, AppMessage, ControlIpcClient, PendingPairing, ServiceMessage},
    protected_windows::protected_windows,
    tls::certificate_fingerprint,
    ActiveSessionInfo, CapturedFrame, CapturedPlane, FileAccess, FrameSource, HostBackend,
    HostConfig, HostError, HostHandle, HostServer, HostSessionEvent, KeepAwakeGuard,
    LiveHostBackend, Microphone, PairingPrompt, SessionPermissions, TrustStore,
};
use iris_proto::{
    auth::{content_sha256, DeviceIdentity},
    frame::{gamepad_buttons, BinaryFrame, GamepadState},
    hid::HidUsage,
    protocol::{
        AuthStatus, CameraInfo, Capabilities, ClientHello, ClipboardContent, ControlMessage,
        CursorShape, DesktopState, DisplayInfo, FollowMode, HostAction, InputEvent, InputMode,
        MediaTransport, MouseButton, StreamQuality, VideoCodec, AUTO_FPS, PROTOCOL_VERSION,
        QUIC_ALPN, QUIC_ATTACHED,
    },
};
use iris_voxl::{
    encoder_trait::{hevc_encode_available, FrameFormat},
    follow::FocusSample,
    gamepad::{GamepadInjector, RumbleEvent},
    live_input::{Injected, KeyAction, MockInputInjector},
    mouse_grab::GrabSample,
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_rustls::{
    client::TlsStream,
    rustls::{
        self,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::{verify_tls13_signature, CryptoProvider},
        pki_types::{CertificateDer, ServerName, UnixTime},
        DigitallySignedStruct, SignatureScheme,
    },
    TlsConnector,
};
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

/// Two small displays, and a record of what clients did.
#[derive(Default)]
struct TestBackend {
    done: Mutex<Vec<String>>,
    unplugged: Mutex<bool>,
    /// A third display, big enough for every hardware encoder.
    big: Mutex<bool>,
    locked: Mutex<bool>,
    focus: Mutex<FocusSample>,
    mouse_grab: Mutex<GrabSample>,
    cursor_shape: Mutex<Option<CursorShape>>,
    clipboard: watch::Sender<Option<ClipboardContent>>,
    /// To every session that takes sound.
    audio: Mutex<Vec<mpsc::Sender<BinaryFrame>>>,
    /// What capturing was told about the cursor, and the display it was on.
    cursor: Arc<Mutex<Vec<(String, bool)>>>,
    /// The qualities that capturing was told, and the display it was on.
    qualities: Arc<Mutex<Vec<(String, StreamQuality)>>>,
    /// The frame rates that capturing was told.
    rates: Arc<Mutex<Vec<u32>>>,
    refresh_rate: Mutex<Option<u32>>,
    gamepads: Arc<Mutex<Vec<GamepadCall>>>,
    /// What the device for microphones did.
    mic: Arc<Mutex<Vec<String>>>,
    /// The displays whose width a client has changed, and the changes in order.
    widths: Arc<Mutex<Widths>>,
    /// One more reference for each session that has the displays blacked out. `None` for a host
    /// that can't.
    privacy_screen: Mutex<Option<Arc<()>>>,
    /// What ends the last one from this computer.
    privacy_exit: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// The cameras by name, and the microphone as "mic", that run now.
    recording: Arc<Mutex<BTreeMap<String, Recording>>>,
}

/// Takes pictures or sound, of at most this size.
type Recording = (Option<(u32, u32)>, Box<dyn FnMut(Bytes) + Send>);

/// Turns a camera or the microphone off.
struct MockRecording(Arc<Mutex<BTreeMap<String, Recording>>>, String);

impl Drop for MockRecording {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

impl TestBackend {
    fn record(&self, name: &str, recording: Recording) -> Result<Box<dyn Any + Send>, String> {
        let before = self.recording.lock().insert(name.into(), recording);
        assert!(before.is_none(), "{name} was on already");
        Ok(Box::new(MockRecording(self.recording.clone(), name.into())))
    }

    /// What runs now, with the size of its pictures.
    fn recording(&self) -> Vec<(String, Option<(u32, u32)>)> {
        let recording = self.recording.lock();
        let recording = recording
            .iter()
            .map(|(name, (max, _))| (name.clone(), *max));
        recording.collect()
    }

    fn take(&self, name: &str, data: &'static [u8]) {
        let mut recording = self.recording.lock();
        recording.get_mut(name).unwrap().1(Bytes::from_static(data));
    }
}

#[derive(Default)]
struct Widths {
    now: Vec<(String, u32)>,
    log: Vec<String>,
}

/// Gives a display its own width back.
struct MockMode(Arc<Mutex<Widths>>, String);

impl Drop for MockMode {
    fn drop(&mut self) {
        let mut widths = self.0.lock();
        let held = widths.now.iter().position(|(id, _)| *id == self.1);
        widths.now.remove(held.unwrap());
        widths.log.push(format!("{} back", self.1));
    }
}

struct MockMic(Arc<Mutex<Vec<String>>>);

impl Drop for MockMic {
    fn drop(&mut self) {
        self.0.lock().push("closed".into());
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum GamepadCall {
    Created,
    Update(u8, GamepadState),
    ReleaseAll,
    Dropped,
}

/// Rumbles as fast as the triggers are held.
struct MockGamepads {
    calls: Arc<Mutex<Vec<GamepadCall>>>,
    on_rumble: Box<dyn Fn(RumbleEvent) + Send + Sync>,
}

impl GamepadInjector for MockGamepads {
    fn update(&mut self, index: u8, state: GamepadState) -> Result<(), String> {
        self.calls.lock().push(GamepadCall::Update(index, state));
        (self.on_rumble)(RumbleEvent {
            index,
            low_freq: state.left_trigger.into(),
            high_freq: state.right_trigger.into(),
        });
        Ok(())
    }

    fn release_all(&mut self) {
        self.calls.lock().push(GamepadCall::ReleaseAll);
    }
}

impl Drop for MockGamepads {
    fn drop(&mut self) {
        self.calls.lock().push(GamepadCall::Dropped);
    }
}

fn camera(id: &str) -> CameraInfo {
    CameraInfo {
        id: id.into(),
        name: id.into(),
        width: 1920,
        height: 1080,
    }
}

fn display(id: &str, width: u32) -> DisplayInfo {
    DisplayInfo {
        id: id.into(),
        name: id.into(),
        x: 0,
        y: 0,
        width,
        height: 48,
        scale_factor: 1.0,
        is_primary: id == "one",
    }
}

impl HostBackend for TestBackend {
    fn capabilities(&self) -> Capabilities {
        let privacy_screen = match *self.privacy_screen.lock() {
            Some(_) => Capabilities::PRIVACY_SCREEN,
            None => Capabilities::default(),
        };
        Capabilities::GAME_MODE | privacy_screen
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, String> {
        let mut displays = vec![display("one", 64), display("two", 128)];
        displays.truncate(if *self.unplugged.lock() { 1 } else { 2 });
        if *self.big.lock() {
            displays.push(DisplayInfo {
                height: 360,
                ..display("big", 640)
            });
        }
        for display in &mut displays {
            // The newest of them.
            let widths = self.widths.lock();
            let changed = widths.now.iter().rfind(|(id, _)| *id == display.id);
            display.width = changed.map_or(display.width, |(_, width)| *width);
        }
        Ok(displays)
    }

    fn open_display(&self, display: &DisplayInfo) -> Result<Box<dyn FrameSource>, String> {
        Ok(Box::new(StillSource {
            unseen: Some(display.clone()),
            display: display.clone(),
            cursor: self.cursor.clone(),
            qualities: self.qualities.clone(),
            rates: self.rates.clone(),
        }))
    }

    fn refresh_rate(&self, _: &DisplayInfo) -> Option<u32> {
        *self.refresh_rate.lock()
    }

    fn match_resolution(
        &self,
        display: &DisplayInfo,
        width: u32,
        _: u32,
    ) -> Result<Option<Box<dyn Any + Send>>, String> {
        let mut widths = self.widths.lock();
        widths.now.push((display.id.clone(), width));
        widths.log.push(format!("{} {width}", display.id));
        let mode = MockMode(self.widths.clone(), display.id.clone());
        Ok(Some(Box::new(mode)))
    }

    fn focus(&self, _: &[DisplayInfo]) -> FocusSample {
        self.focus.lock().clone()
    }

    fn mouse_grab(&self, _: &[DisplayInfo]) -> GrabSample {
        *self.mouse_grab.lock()
    }

    fn sample_cursor_shape(&self) -> Option<CursorShape> {
        self.cursor_shape.lock().clone()
    }

    fn input(&self, event: InputEvent, display: Option<&DisplayInfo>) {
        let on = display.map_or("-", |d| &d.id);
        self.done.lock().push(format!("{on}: {event:?}"));
    }

    fn set_clipboard(&self, content: ClipboardContent) {
        self.done.lock().push(format!("{content:?}"));
        self.clipboard.send_replace(Some(content));
    }

    fn clipboard(&self) -> watch::Receiver<Option<ClipboardContent>> {
        self.clipboard.subscribe()
    }

    fn desktop_state(&self) -> DesktopState {
        if *self.locked.lock() {
            DesktopState::LockScreen
        } else {
            DesktopState::UserDesktop
        }
    }

    fn send_sas(&self) {
        self.done.lock().push("sas".into());
    }

    fn host_action(&self, action: HostAction) {
        self.done.lock().push(format!("{action:?}"));
    }

    fn wake_display(&self) {
        self.done.lock().push("wake".into());
    }

    fn privacy_screen(
        &self,
        on_exit: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn Send + Sync>, String> {
        let screen = self.privacy_screen.lock().clone();
        *self.privacy_exit.lock() = Some(on_exit);
        Ok(Box::new(screen.ok_or("none")?))
    }

    fn gamepads(
        &self,
        on_rumble: Box<dyn Fn(RumbleEvent) + Send + Sync>,
    ) -> Result<Box<dyn GamepadInjector>, String> {
        let calls = self.gamepads.clone();
        calls.lock().push(GamepadCall::Created);
        Ok(Box::new(MockGamepads { calls, on_rumble }))
    }

    fn audio(&self) -> Option<mpsc::Receiver<BinaryFrame>> {
        let (sender, receiver) = mpsc::channel(4);
        self.audio.lock().push(sender);
        Some(receiver)
    }

    fn microphone(&self) -> Option<Microphone> {
        let device = MockMic(self.mic.clone());
        device.0.lock().push("open".into());
        Some(Box::new(move |pcm| {
            device.0.lock().push(format!("{pcm:?}"));
        }))
    }

    fn cameras(&self) -> Result<Vec<CameraInfo>, String> {
        Ok(["front", "back"].map(camera).into())
    }

    fn open_camera(
        &self,
        id: &str,
        max: (u32, u32),
        on_frame: Box<dyn FnMut(Bytes) + Send>,
    ) -> Result<Box<dyn Any + Send>, String> {
        self.record(id, (Some(max), on_frame))
    }

    fn open_host_mic(
        &self,
        on_pcm: Box<dyn FnMut(Bytes) + Send>,
    ) -> Result<Box<dyn Any + Send>, String> {
        self.record("mic", (None, on_pcm))
    }

    fn set_audio_muted(&self, muted: bool) {
        self.done.lock().push(format!("muted: {muted}"));
    }
}

/// A display on which nothing changes, so it has only one frame each time it is opened.
/// Showing the cursor or not makes another, and so does a quality, of which `Native` has twice the
/// size.
struct StillSource {
    unseen: Option<DisplayInfo>,
    display: DisplayInfo,
    cursor: Arc<Mutex<Vec<(String, bool)>>>,
    qualities: Arc<Mutex<Vec<(String, StreamQuality)>>>,
    rates: Arc<Mutex<Vec<u32>>>,
}

impl FrameSource for StillSource {
    fn next_frame(&mut self) -> Result<Option<CapturedFrame>, String> {
        thread::sleep(Duration::from_millis(5));
        let Some(display) = self.unseen.take() else {
            return Ok(None);
        };
        let (w, h) = (display.width as usize, display.height as usize);
        let plane = |stride: usize, rows: usize| CapturedPlane {
            data: vec![128; stride * rows].into(),
            stride,
        };
        Ok(Some(CapturedFrame {
            format: FrameFormat::I420,
            width: display.width,
            height: display.height,
            planes: vec![plane(w, h), plane(w / 2, h / 2), plane(w / 2, h / 2)],
            timestamp_us: 1,
        }))
    }

    fn switch_display(&mut self, display: &DisplayInfo) -> Result<(), String> {
        self.unseen = Some(display.clone());
        self.display = display.clone();
        Ok(())
    }

    fn set_show_cursor(&mut self, show: bool) {
        self.unseen = Some(self.display.clone());
        self.cursor.lock().push((self.display.id.clone(), show));
    }

    fn set_quality(&mut self, quality: StreamQuality) -> Result<(), String> {
        let mut display = self.display.clone();
        if quality == StreamQuality::Native {
            display.width *= 2;
            display.height *= 2;
        }
        self.unseen = Some(display);
        let told = (self.display.id.clone(), quality);
        self.qualities.lock().push(told);
        Ok(())
    }

    fn set_target_fps(&mut self, fps: u32) {
        self.rates.lock().push(fps);
    }
}

struct Fixture {
    host: HostHandle,
    backend: Arc<TestBackend>,
    prompts: mpsc::Receiver<PairingPrompt>,
    sessions: mpsc::UnboundedReceiver<HostSessionEvent>,
    dir: tempfile::TempDir,
}

async fn start_in(dir: tempfile::TempDir) -> Fixture {
    let files = FileAccess::Jailed(dir.path().join("files"));
    start_with(dir, files).await
}

async fn start_with(dir: tempfile::TempDir, files: FileAccess) -> Fixture {
    start_requiring_app(dir, files, false).await
}

async fn start_requiring_app(
    dir: tempfile::TempDir,
    files: FileAccess,
    require_app_connected: bool,
) -> Fixture {
    let (pairing, prompts) = mpsc::channel(4);
    let backend = Arc::new(TestBackend::default());
    let mut config = HostConfig::new(dir.path().into(), pairing);
    config.bind_addr = ([127, 0, 0, 1], 0).into();
    config.device_name = "Desk".into();
    config.backend = backend.clone();
    config.files = files;
    config.require_app_connected = require_app_connected;
    let (events, sessions) = mpsc::unbounded_channel();
    config.sessions = Some(events);
    Fixture {
        host: HostServer::start(config).await.unwrap(),
        backend,
        prompts,
        sessions,
        dir,
    }
}

async fn start() -> Fixture {
    start_in(tempfile::tempdir().unwrap()).await
}

/// Accepts only the certificate with this fingerprint, as a client that pinned it does.
#[derive(Debug)]
struct Pinned(String, Arc<CryptoProvider>);

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if certificate_fingerprint(certificate) == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("wrong certificate".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.1.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signature, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.1.signature_verification_algorithms.supported_schemes()
    }
}

async fn connect(host: &HostHandle) -> TlsStream<TcpStream> {
    // Windows refuses to connect to an unspecified address, which some hosts here listen on.
    let port = host.status().bind_addr.port();
    connect_to(host, (Ipv4Addr::LOCALHOST, port).into()).await
}

/// Trusts only the certificate of `host`.
fn tls_config(host: &HostHandle) -> rustls::ClientConfig {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let pinned = Pinned(host.tls_fingerprint().into(), provider.clone());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(pinned))
        .with_no_client_auth()
}

async fn connect_to(host: &HostHandle, addr: SocketAddr) -> TlsStream<TcpStream> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    TlsConnector::from(Arc::new(tls_config(host)))
        .connect("localhost".try_into().unwrap(), tcp)
        .await
        .unwrap()
}

/// One HTTP request; returns the status and body.
async fn http(host: &HostHandle, request: &str, token: Option<&str>, body: &str) -> (u16, String) {
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    let length = body.len();
    let request = format!(
        "{request} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}Content-Length: {length}\r\n\r\n{body}"
    );
    let mut stream = connect(host).await;
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    // The host may close without a TLS goodbye.
    let _ = stream.read_to_end(&mut response).await;
    let response = String::from_utf8(response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, body.into())
}

/// What most clients here can do.
const CLIPBOARD: Capabilities = Capabilities::CLIPBOARD;

/// A connection, and what the host can do.
struct Client(WebSocketStream<TlsStream<TcpStream>>, Capabilities);

impl Client {
    /// Connects and sends the hello of `identity`, returning the host's key and nonce.
    async fn hello(
        host: &HostHandle,
        identity: &DeviceIdentity,
        capabilities: Capabilities,
    ) -> (Self, [u8; 32], [u8; 32]) {
        let (socket, _) =
            tokio_tungstenite::client_async("wss://localhost/ws", connect(host).await)
                .await
                .unwrap();
        let mut client = Self(socket, Capabilities::default());
        client
            .send(ControlMessage::ClientHello(ClientHello {
                protocol_version: PROTOCOL_VERSION,
                public_key: identity.public_key(),
                device_name: "Laptop\u{1b}[2J".into(),
                capabilities,
            }))
            .await;
        let ControlMessage::ServerHello(hello) = client.control().await else {
            panic!("no server hello");
        };
        assert_eq!(hello.device_name, "Desk");
        client.1 = hello.capabilities;
        let ControlMessage::AuthChallenge { nonce } = client.control().await else {
            panic!("no challenge");
        };
        (client, hello.public_key, nonce)
    }

    /// Goes as far as the host's verdict on the signature.
    async fn authenticate(
        host: &HostHandle,
        identity: &DeviceIdentity,
        capabilities: Capabilities,
    ) -> (Self, Value) {
        let (mut client, host_key, nonce) = Self::hello(host, identity, capabilities).await;
        let signature = identity.sign_challenge(&host_key, &nonce);
        client
            .send(ControlMessage::AuthResponse { signature })
            .await;
        let verdict = client.text().await;
        (client, verdict)
    }

    /// Connects as an already paired client and reads the first display list.
    async fn paired(f: &Fixture) -> (Self, String) {
        Self::paired_with(&f.host).await
    }

    async fn paired_with(host: &HostHandle) -> (Self, String) {
        Self::paired_as(host, CLIPBOARD).await
    }

    async fn paired_as(host: &HostHandle, capabilities: Capabilities) -> (Self, String) {
        let identity = DeviceIdentity::generate();
        let key = identity.public_key();
        host.trust().add_trusted(&key, "test").unwrap();
        let (mut client, verdict) = Self::authenticate(host, &identity, capabilities).await;
        assert_eq!(verdict["status"], "accepted");
        assert!(matches!(
            client.control().await,
            ControlMessage::DesktopStateChanged { .. }
        ));
        assert!(matches!(
            client.control().await,
            ControlMessage::DisplayList { .. }
        ));
        (client, verdict["session_token"].as_str().unwrap().into())
    }

    async fn send(&mut self, message: ControlMessage) {
        let text = serde_json::to_string(&message).unwrap();
        self.0.send(Message::text(text)).await.unwrap();
    }

    async fn send_frame(&mut self, frame: BinaryFrame) {
        let mut buffer = Default::default();
        frame.encode(&mut buffer);
        self.0.send(Message::Binary(buffer.freeze())).await.unwrap();
    }

    /// The next text or binary message, or `None` when the host has hung up.
    async fn next(&mut self) -> Option<Message> {
        loop {
            let next = timeout(Duration::from_secs(10), self.0.next());
            match next.await.expect("the host went quiet") {
                Some(Ok(m @ (Message::Text(_) | Message::Binary(_)))) => return Some(m),
                Some(Ok(Message::Close(_)) | Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    }

    /// Skips the statistics, which can come at any time.
    async fn text(&mut self) -> Value {
        loop {
            if let Message::Text(text) = self.next().await.expect("the host hung up") {
                let message: Value = serde_json::from_str(&text).unwrap();
                if message["type"] != "stream_stats" {
                    return message;
                }
            }
        }
    }

    async fn stats(&mut self) -> ControlMessage {
        loop {
            if let Message::Text(text) = self.next().await.expect("the host hung up") {
                let message = serde_json::from_str(&text).unwrap();
                if matches!(message, ControlMessage::StreamStats { .. }) {
                    return message;
                }
            }
        }
    }

    async fn control(&mut self) -> ControlMessage {
        serde_json::from_value(self.text().await).unwrap()
    }

    /// Skips to the next video frame.
    async fn video(&mut self) -> (bool, u32) {
        let (keyframe, display_gen, _) = self.video_in().await;
        (keyframe, display_gen)
    }

    /// Like [`video`](Self::video), with the codec, which is checked to be that of the data.
    async fn video_in(&mut self) -> (bool, u32, VideoCodec) {
        loop {
            if let Message::Binary(data) = self.next().await.expect("the host hung up") {
                match BinaryFrame::decode(data).unwrap() {
                    BinaryFrame::Video {
                        keyframe,
                        codec,
                        display_gen,
                        data,
                        ..
                    } => {
                        if keyframe {
                            // The header of a VPS, which only HEVC has.
                            let vps = data.windows(4).any(|w| w == [0, 0, 1, 0x40]);
                            assert_eq!(vps, codec == VideoCodec::Hevc);
                        }
                        return (keyframe, display_gen, codec);
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    /// Skips to the next binary frame that is no video.
    async fn not_video(&mut self) -> BinaryFrame {
        loop {
            if let Message::Binary(data) = self.next().await.expect("the host hung up") {
                let frame = BinaryFrame::decode(data).unwrap();
                if !matches!(frame, BinaryFrame::Video { .. }) {
                    return frame;
                }
            }
        }
    }

    /// Returns once the host has handled everything sent so far.
    async fn sync(&mut self) {
        self.send(ControlMessage::Ping { client_ts_us: 42 }).await;
        loop {
            if let ControlMessage::Pong { client_ts_us, .. } = self.control().await {
                assert_eq!(client_ts_us, 42);
                return;
            }
        }
    }

    async fn is_closed(&mut self) -> bool {
        while let Some(message) = self.next().await {
            assert!(!message.is_text(), "{message:?}");
        }
        true
    }
}

#[tokio::test]
async fn healthz_needs_no_session() {
    let f = start().await;
    let (status, body) = http(&f.host, "GET /healthz", None, "").await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["device_id"], f.host.status().device_id);
    assert_eq!(body["name"], "Desk");
    assert_eq!(body["os"], std::env::consts::OS);
    assert_eq!(body["protocol_version"], PROTOCOL_VERSION);
}

#[tokio::test]
async fn unknown_client_pairs_and_stays_paired_across_restarts() {
    let mut f = start().await;
    let identity = DeviceIdentity::generate();
    let (mut client, verdict) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    let promised = Capabilities::GAME_MODE | Capabilities::MULTI_MONITOR;
    let promised = promised | Capabilities::FILE_TRANSFER | Capabilities::QUIC_MEDIA;
    let promised = promised | Capabilities::KEEP_AWAKE | Capabilities::TARGET_FPS;
    let promised = promised | Capabilities::BITRATE_LIMIT | Capabilities::REMOTE_CONTROL;
    assert_eq!(client.1, promised);
    assert_eq!(verdict["status"], "pairing_required");
    assert_eq!(f.host.status().connected_clients, 0);
    client.send(ControlMessage::PairRequest).await;

    let prompt = f.prompts.recv().await.unwrap();
    assert_eq!(prompt.device_id, identity.device_id().to_string());
    assert_eq!(prompt.public_key, identity.public_key());
    assert_eq!(prompt.device_name, "Laptop[2J", "no control characters");
    prompt.responder.send(true).unwrap();

    let decision = ControlMessage::PairDecision { accepted: true };
    assert_eq!(client.control().await, decision);
    assert_eq!(client.text().await["status"], "accepted");
    let state = DesktopState::UserDesktop;
    let desktop = ControlMessage::DesktopStateChanged { state };
    assert_eq!(client.control().await, desktop);
    let ControlMessage::DisplayList { displays } = client.control().await else {
        panic!("no display list");
    };
    assert_eq!(displays, [display("one", 64), display("two", 128)]);

    let status = f.host.status();
    assert_eq!(status.connected_clients, 1);
    assert!(status.running);

    let fingerprint = f.host.tls_fingerprint().to_string();
    timeout(Duration::from_secs(5), f.host.shutdown())
        .await
        .expect("shutdown hangs");
    let f = start_in(f.dir).await;
    assert_eq!(f.host.status().device_id, status.device_id);
    assert_eq!(f.host.tls_fingerprint(), fingerprint);
    let (_, verdict) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    assert_eq!(verdict["status"], "accepted");
}

#[tokio::test]
async fn declined_and_unproven_clients_get_nothing() {
    let mut f = start().await;
    let identity = DeviceIdentity::generate();

    let (mut client, _) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    client.send(ControlMessage::PairRequest).await;
    let prompt = f.prompts.recv().await.unwrap();
    prompt.responder.send(false).unwrap();
    let decision = ControlMessage::PairDecision { accepted: false };
    assert_eq!(client.control().await, decision);
    let verdict = client.text().await;
    assert_eq!(verdict["status"], "rejected");
    assert_eq!(verdict["reason"], Value::Null);
    assert!(client.is_closed().await);

    // Claims a paired key without having it, after trying to skip ahead.
    let key = identity.public_key();
    f.host.trust().add_trusted(&key, "test").unwrap();
    let (mut client, host_key, nonce) = Client::hello(&f.host, &identity, CLIPBOARD).await;
    client.send(ControlMessage::PairRequest).await;
    client.send(ControlMessage::SendSas).await;
    let signature = DeviceIdentity::generate().sign_challenge(&host_key, &nonce);
    client
        .send(ControlMessage::AuthResponse { signature })
        .await;
    let rejected = ControlMessage::AuthResult {
        status: AuthStatus::Rejected,
        session_token: None,
        reason: None,
    };
    assert_eq!(client.control().await, rejected);
    assert!(client.is_closed().await);
    assert!(f.prompts.try_recv().is_err());
    assert!(f.backend.done.lock().is_empty());
}

#[tokio::test]
async fn input_and_commands_reach_the_backend() {
    let f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    let (keyframe, display_gen) = client.video().await;
    assert!(keyframe);

    let key = |down| BinaryFrame::RawKey {
        hid_usage: HidUsage::LEFT_CTRL,
        down,
    };
    let click = |x, display_gen| ControlMessage::InputEvent {
        event: InputEvent::MouseMoveAbs {
            x,
            y: 0.5,
            display_gen,
        },
    };
    client.send_frame(key(true)).await;
    client
        .send_frame(BinaryFrame::MouseRelative { dx: 1, dy: 1 })
        .await; // not in desktop mode
    client.send(click(7.0, display_gen)).await;
    client.send(click(0.1, display_gen + 1)).await; // another picture
    let mode = InputMode::Game;
    client.send(ControlMessage::SetInputMode { mode }).await;
    client
        .send_frame(BinaryFrame::MouseRelative { dx: 3, dy: -4 })
        .await;
    client.send_frame(key(true)).await;
    client.send(click(0.5, display_gen)).await; // not in game mode

    for sequence in [5, 5, 6] {
        let text = format!("copy {sequence}");
        client
            .send(ControlMessage::ClipboardUpdate {
                sequence,
                content_hash: content_sha256(text.as_bytes()),
                content: ClipboardContent::Text(text),
            })
            .await;
    }
    client.send(ControlMessage::SendSas).await;
    client.send(ControlMessage::WakeDisplay).await;
    client.sync().await;
    client.0.close(None).await.unwrap();
    assert!(client.is_closed().await);

    // The host is done with the session once it no longer counts.
    while f.host.status().connected_clients > 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let raw_key = InputEvent::RawKey {
        hid_usage: HidUsage::LEFT_CTRL,
        down: true,
    };
    assert_eq!(
        *f.backend.done.lock(),
        [
            "wake".into(),
            format!("one: {raw_key:?}"),
            format!("one: MouseMoveAbs {{ x: 1.0, y: 0.5, display_gen: {display_gen} }}"),
            "one: ReleaseAllKeys".into(),
            "one: MouseMoveRel { dx: 3, dy: -4 }".into(),
            format!("one: {raw_key:?}"),
            r#"Text("copy 5")"#.into(),
            r#"Text("copy 6")"#.into(),
            "sas".into(),
            "wake".into(),
            "one: ReleaseAllKeys".into(),
            "muted: false".into(),
        ]
    );
}

#[tokio::test]
async fn a_remote_control_points_and_types_without_getting_the_screen() {
    let mut f = start().await;
    let identity = DeviceIdentity::generate();
    let key = identity.public_key();
    f.host.trust().add_trusted(&key, "test").unwrap();
    let (mut client, verdict) =
        Client::authenticate(&f.host, &identity, Capabilities::REMOTE_CONTROL).await;
    assert!(client.1.contains(Capabilities::REMOTE_CONTROL));
    assert_eq!(verdict["status"], "accepted");
    assert!(verdict.get("session_token").is_none_or(Value::is_null));
    let Some(HostSessionEvent::Connected(session)) = f.sessions.recv().await else {
        panic!("the host's user was not told");
    };
    assert!(session.remote_control && !session.camera_monitor);
    let state = DesktopState::UserDesktop;
    let told = ControlMessage::DesktopStateChanged { state };
    assert_eq!(client.control().await, told);

    // Neither asking for a picture nor time brings one.
    client.send(ControlMessage::RequestKeyframe).await;
    let resolution = ControlMessage::SetPreferredResolution {
        width: 640,
        height: 480,
    };
    client.send(resolution).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    client
        .send_frame(BinaryFrame::MouseRelative { dx: 3, dy: -4 })
        .await;
    let text = InputEvent::TextInput { text: "hi".into() };
    let event = text.clone();
    client.send(ControlMessage::InputEvent { event }).await;
    let client_ts_us = 7;
    client.send(ControlMessage::Ping { client_ts_us }).await;
    // The very next message.
    assert!(matches!(
        client.control().await,
        ControlMessage::Pong {
            client_ts_us: 7,
            ..
        }
    ));
    let done = f.backend.done.lock().clone();
    let moved = "-: MouseMoveRel { dx: 3, dy: -4 }".into();
    assert_eq!(done, ["wake".into(), moved, format!("-: {text:?}")]);
    assert!(f.backend.widths.lock().log.is_empty());
}

#[tokio::test]
async fn clients_hear_of_the_lock_screen_and_can_send_ctrl_alt_del() {
    let f = start().await;
    *f.backend.locked.lock() = true;
    let identity = DeviceIdentity::generate();
    let key = identity.public_key();
    f.host.trust().add_trusted(&key, "test").unwrap();
    let (mut client, _) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    let desktop = |state| ControlMessage::DesktopStateChanged { state };
    assert_eq!(client.control().await, desktop(DesktopState::LockScreen));
    for _ in ["display_list", "display_changed"] {
        client.control().await;
    }

    client.send(ControlMessage::SendSas).await;
    client.sync().await;
    assert_eq!(*f.backend.done.lock(), ["wake", "sas"]);

    // Only changes are reported, to everyone.
    let (mut other, _) = Client::paired(&f).await;
    other.control().await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    *f.backend.locked.lock() = false;
    for client in [&mut client, &mut other] {
        assert_eq!(client.control().await, desktop(DesktopState::UserDesktop));
    }
}

/// The live backend's input, on displays that every machine has.
struct LiveInputBackend(LiveHostBackend, TestBackend);

impl HostBackend for LiveInputBackend {
    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, String> {
        self.1.displays()
    }

    fn open_display(&self, display: &DisplayInfo) -> Result<Box<dyn FrameSource>, String> {
        self.1.open_display(display)
    }

    fn input(&self, event: InputEvent, display: Option<&DisplayInfo>) {
        self.0.input(event, display);
    }

    fn host_action(&self, action: HostAction) {
        self.0.host_action(action);
    }

    fn wake_display(&self) {
        self.0.wake_display();
    }
}

#[tokio::test]
async fn live_backend_injects_input_and_lets_go_of_it() {
    let mock = MockInputInjector::default();
    let live = LiveHostBackend::with_injector(mock.clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut config = HostConfig::new(dir.path().into(), mpsc::channel(1).0);
    config.bind_addr = ([127, 0, 0, 1], 0).into();
    config.device_name = "Desk".into();
    config.backend = Arc::new(LiveInputBackend(live, TestBackend::default()));
    let host = HostServer::start(config).await.unwrap();
    let (mut client, _) = Client::paired_with(&host).await;
    assert!(client
        .1
        .contains(Capabilities::GAME_MODE | Capabilities::FULL_HOTKEY_CAPTURE));
    let host_actions = cfg!(any(windows, target_os = "macos"));
    assert_eq!(client.1.contains(Capabilities::HOST_ACTIONS), host_actions);
    let resolutions = client.1.contains(Capabilities::MATCH_RESOLUTION);
    assert_eq!(resolutions, cfg!(any(windows, target_os = "macos")));
    let (_, display_gen) = client.video().await;

    // The injecting thread runs behind the session.
    let injected = async |expected: &[Injected]| {
        let mut all = Vec::new();
        let _ = timeout(Duration::from_secs(5), async {
            while all.len() < expected.len() {
                all.extend(mock.take());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert_eq!(all, expected);
    };
    let input = |event| ControlMessage::InputEvent { event };
    let point = |x, display_gen| {
        input(InputEvent::MouseMoveAbs {
            x,
            y: 0.5,
            display_gen,
        })
    };
    let key = |hid_usage, down| BinaryFrame::RawKey { hid_usage, down };
    let button = |down| {
        input(InputEvent::MouseButton {
            button: MouseButton::Left,
            down,
        })
    };
    let turn = BinaryFrame::MouseRelative { dx: 3, dy: -4 };

    client.send(point(0.1, display_gen + 1)).await; // another picture
    client.send(point(0.25, display_gen)).await;
    client.send_frame(turn.clone()).await; // not in desktop mode
    client.send(button(true)).await;
    client.send_frame(key(HidUsage::LEFT_ALT, true)).await;
    client.send_frame(key(HidUsage::TAB, true)).await;
    client.send_frame(key(HidUsage::TAB, false)).await;
    client
        .send(input(InputEvent::MouseScroll { dx: 0.0, dy: 1.0 }))
        .await;
    let text = "é".to_string();
    client.send(input(InputEvent::TextInput { text })).await;
    let mode = InputMode::Game;
    client.send(ControlMessage::SetInputMode { mode }).await;
    injected(&[
        Injected::WakeDisplay,
        Injected::MoveTo {
            display_id: "one".into(),
            x: 0.25,
            y: 0.5,
        },
        Injected::Button(MouseButton::Left, true),
        Injected::RawKey(HidUsage::LEFT_ALT, KeyAction::Down),
        Injected::RawKey(HidUsage::TAB, KeyAction::Down),
        Injected::RawKey(HidUsage::TAB, KeyAction::Up),
        Injected::Scroll(0.0, 1.0),
        Injected::Text("é".into()),
        Injected::RawKey(HidUsage::LEFT_ALT, KeyAction::Up),
        Injected::Button(MouseButton::Left, false),
    ])
    .await;

    client.send(point(0.5, display_gen)).await; // not in game mode
    client.send_frame(turn).await;
    client.send_frame(key(HidUsage::W, true)).await;
    let mode = InputMode::Desktop;
    client.send(ControlMessage::SetInputMode { mode }).await;
    client.send(ControlMessage::WakeDisplay).await;
    injected(&[
        Injected::MoveBy(3, -4),
        Injected::RawKey(HidUsage::W, KeyAction::Down),
        Injected::RawKey(HidUsage::W, KeyAction::Up),
        Injected::WakeDisplay,
    ])
    .await;

    // The others would lock or restart this machine, and macOS would open the program.
    #[cfg(windows)]
    {
        client.send_frame(key(HidUsage::W, true)).await;
        let action = HostAction::TaskManager;
        client.send(ControlMessage::HostAction { action }).await;
        let escape = |action| Injected::KeySym {
            keysym: 0xff1b,
            action,
            shortcut: true,
        };
        injected(&[
            Injected::RawKey(HidUsage::W, KeyAction::Down),
            Injected::RawKey(HidUsage::W, KeyAction::Up),
            Injected::RawKey(HidUsage::LEFT_CTRL, KeyAction::Down),
            Injected::RawKey(HidUsage::LEFT_SHIFT, KeyAction::Down),
            escape(KeyAction::Down),
            escape(KeyAction::Up),
            Injected::RawKey(HidUsage::LEFT_SHIFT, KeyAction::Up),
            Injected::RawKey(HidUsage::LEFT_CTRL, KeyAction::Up),
        ])
        .await;
    }

    // The connection breaks without a goodbye.
    client.send(button(true)).await;
    client.send_frame(key(HidUsage::W, true)).await;
    client.sync().await;
    drop(client);
    injected(&[
        Injected::Button(MouseButton::Left, true),
        Injected::RawKey(HidUsage::W, KeyAction::Down),
        Injected::RawKey(HidUsage::W, KeyAction::Up),
        Injected::Button(MouseButton::Left, false),
    ])
    .await;
    host.shutdown().await;
}

#[tokio::test]
async fn stream_moves_between_displays() {
    let f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    let changed = |id, width| ControlMessage::DisplayChanged {
        display: display(id, width),
    };
    assert_eq!(client.control().await, changed("one", 64));
    let (_, first) = client.video().await;

    // Selected, then followed back, then selected again without following undoing it.
    let two = || ControlMessage::SelectDisplay {
        display_id: "two".into(),
    };
    client.send(two()).await;
    assert_eq!(client.control().await, changed("two", 128));
    assert_eq!(client.video().await, (true, first + 1));
    assert_eq!(f.host.status().active_display_id.as_deref(), Some("two"));

    f.backend.focus.lock().cursor_display = Some("one".into());
    let mode = FollowMode::Cursor;
    client.send(ControlMessage::SetFollowMode { mode }).await;
    assert_eq!(client.control().await, changed("one", 64));
    assert_eq!(client.video().await, (true, first + 2));
    client.send(two()).await;
    assert_eq!(client.control().await, changed("two", 128));

    // Grazing the other display does nothing, and going there does.
    f.backend.focus.lock().cursor_display = Some("two".into());
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.backend.focus.lock().cursor_display = Some("one".into());
    tokio::time::sleep(Duration::from_millis(20)).await;
    f.backend.focus.lock().cursor_display = Some("two".into());
    client.sync().await;

    // Unplugged: the next message is the new list, so following left the choice alone.
    tokio::time::sleep(Duration::from_millis(700)).await;
    *f.backend.unplugged.lock() = true;
    let list = ControlMessage::DisplayList {
        displays: vec![display("one", 64)],
    };
    assert_eq!(client.control().await, list);
    assert_eq!(client.control().await, changed("one", 64));
    assert_eq!(client.video().await, (true, first + 4));

    client.send(ControlMessage::RequestKeyframe).await;
    assert_eq!(client.control().await, changed("one", 64));
    while client.video().await != (true, first + 5) {}
}

#[tokio::test]
async fn the_host_cursor_is_toggled_without_a_new_stream() {
    let f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    let (_, first) = client.video().await;
    let told = async |count| {
        let wait = async {
            while f.backend.cursor.lock().len() < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(5), wait).await.unwrap();
        f.backend.cursor.lock().last().cloned().unwrap()
    };
    assert_eq!(told(1).await, ("one".into(), false));
    client
        .send(ControlMessage::SetShowHostCursor { show: true })
        .await;
    assert_eq!(told(2).await, ("one".into(), true));
    // Later pictures continue the stream.
    assert_eq!(client.video().await, (false, first));

    // The same capture goes on to the next display, so it isn't told again.
    let display_id = "two".into();
    client
        .send(ControlMessage::SelectDisplay { display_id })
        .await;
    while client.video().await != (true, first + 1) {}
    client
        .send(ControlMessage::SetShowHostCursor { show: false })
        .await;
    assert_eq!(told(3).await, ("two".into(), false));
}

#[tokio::test]
async fn follow_modes_choose_what_to_follow() {
    let f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    let shown = async |client: &mut Client| {
        let ControlMessage::DisplayChanged { display } = client.control().await else {
            panic!("no display change");
        };
        display.id
    };
    assert_eq!(shown(&mut client).await, "one");
    *f.backend.focus.lock() = FocusSample {
        cursor_display: Some("one".into()),
        active_window_display: Some("two".into()),
    };
    let set = |mode| ControlMessage::SetFollowMode { mode };

    client.send(set(FollowMode::ActiveWindow)).await;
    assert_eq!(shown(&mut client).await, "two");
    client.send(set(FollowMode::Cursor)).await;
    assert_eq!(shown(&mut client).await, "one");

    // Whichever moved last.
    client.send(set(FollowMode::Both)).await;
    assert_eq!(shown(&mut client).await, "two");
    f.backend.focus.lock().cursor_display = Some("two".into());
    tokio::time::sleep(Duration::from_millis(300)).await;
    f.backend.focus.lock().cursor_display = Some("one".into());
    assert_eq!(shown(&mut client).await, "one");

    // Off: only what the client asks for, which is the next message.
    client.send(set(FollowMode::Off)).await;
    client.sync().await;
    f.backend.focus.lock().cursor_display = Some("two".into());
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.sync().await;
    assert_eq!(f.host.status().active_display_id.as_deref(), Some("one"));
}

#[tokio::test]
async fn clients_that_ask_hear_when_a_game_grabs_the_mouse() {
    let f = start().await;
    let (mut client, _) = Client::paired_as(&f.host, Capabilities::AUTO_GAME_MODE).await;
    // Doesn't know the message, so it must not get any.
    let (mut old, _) = Client::paired(&f).await;
    for client in [&mut client, &mut old] {
        assert!(matches!(
            client.control().await,
            ControlMessage::DisplayChanged { .. }
        ));
    }

    for grabbed in [true, false] {
        f.backend.mouse_grab.lock().cursor_clipped = grabbed;
        // The next message, so nothing came before the change, and it came once.
        assert_eq!(
            client.control().await,
            ControlMessage::MouseGrabChanged { grabbed }
        );
    }
    for client in [&mut client, &mut old] {
        client.send(ControlMessage::Ping { client_ts_us: 1 }).await;
        assert!(matches!(
            client.control().await,
            ControlMessage::Pong { .. }
        ));
    }
}

#[tokio::test]
async fn clients_that_ask_hear_what_the_cursor_looks_like() {
    let f = start().await;
    let (mut client, _) = Client::paired_as(&f.host, Capabilities::CURSOR_SHAPE).await;
    // Doesn't know the message, so it must not get any.
    let (mut old, _) = Client::paired(&f).await;
    for client in [&mut client, &mut old] {
        assert!(matches!(
            client.control().await,
            ControlMessage::DisplayChanged { .. }
        ));
    }
    let custom = CursorShape::Custom {
        hash: 1,
        width: 1,
        height: 1,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba: vec![255; 4],
    };
    let hidden = CursorShape::Hidden;
    for (look, shape) in [
        (&custom, custom.clone()),
        (&hidden, hidden.clone()),
        (&custom, CursorShape::Cached { hash: 1 }),
    ] {
        *f.backend.cursor_shape.lock() = Some(look.clone());
        // The next message, so each change came once.
        assert_eq!(
            client.control().await,
            ControlMessage::CursorShape { shape }
        );
    }

    // Nothing while the video shows the cursor, and the news after that.
    client
        .send(ControlMessage::SetShowHostCursor { show: true })
        .await;
    client.sync().await;
    *f.backend.cursor_shape.lock() = Some(hidden.clone());
    tokio::time::sleep(Duration::from_millis(200)).await;
    client.sync().await;
    client
        .send(ControlMessage::SetShowHostCursor { show: false })
        .await;
    let shape = hidden;
    assert_eq!(
        client.control().await,
        ControlMessage::CursorShape { shape }
    );
    old.sync().await;
}

#[tokio::test]
async fn statistics_arrive_every_second() {
    let f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    let connected = Instant::now();
    let ControlMessage::StreamStats {
        fps,
        bitrate_kbps: _,
        encode_ms,
        codec,
    } = client.stats().await
    else {
        unreachable!()
    };
    assert_eq!(codec, VideoCodec::H264);
    // The one frame that a still display has.
    assert!(fps > 0.0 && fps <= 1.0, "{fps}");
    assert!(encode_ms > 0.0);
    // Starting the stream can take seconds on a busy machine, so only the gap has a limit.
    let first = Instant::now();
    client.stats().await;
    let (elapsed, gap) = (connected.elapsed(), first.elapsed());
    assert!(elapsed >= Duration::from_millis(1500), "{elapsed:?}");
    assert!(gap < Duration::from_secs(5), "{gap:?}");
}

#[tokio::test]
async fn clients_choose_the_codec() {
    let f = start().await;
    *f.backend.big.lock() = true;
    let (mut client, _) = Client::paired(&f).await;
    let display_id = "big".into();
    client
        .send(ControlMessage::SelectDisplay { display_id })
        .await;
    while client.video_in().await != (true, 2, VideoCodec::H264) {}

    // H.264 stands in where there is no HEVC. AV1 and a repeated choice change nothing, or the
    // generation would be another.
    let hevc = if hevc_encode_available() {
        VideoCodec::Hevc
    } else {
        VideoCodec::H264
    };
    for (choice, display_gen, codec) in [
        (VideoCodec::Hevc, 3, hevc),
        (VideoCodec::H264, 4, VideoCodec::H264),
        (VideoCodec::Hevc, 5, hevc),
    ] {
        for codec in [VideoCodec::Av1, choice, choice] {
            client.send(ControlMessage::SetVideoCodec { codec }).await;
        }
        assert_eq!(client.video_in().await, (true, display_gen, codec));
    }
    // The first may be from before the last switch.
    client.stats().await;
    let ControlMessage::StreamStats { codec, .. } = client.stats().await else {
        unreachable!()
    };
    assert_eq!(codec, hevc);
}

#[tokio::test]
async fn clients_choose_the_quality() {
    let f = start().await;
    *f.backend.big.lock() = true;
    let (mut client, _) = Client::paired(&f).await;
    let display_id = "big".into();
    client
        .send(ControlMessage::SelectDisplay { display_id })
        .await;
    while client.video().await != (true, 2) {}

    // A repeated choice changes nothing, or the generation would be another.
    for (quality, display_gen) in [
        (StreamQuality::Native, 3),
        (StreamQuality::Sharp, 4),
        (StreamQuality::Balanced, 5),
    ] {
        for _ in 0..2 {
            client
                .send(ControlMessage::SetStreamQuality { quality })
                .await;
        }
        // Nothing in the old size goes out as a part of the new generation.
        assert_eq!(client.video().await, (true, display_gen));
        let told = f.backend.qualities.lock().last().cloned();
        assert_eq!(told, Some(("big".into(), quality)));
    }
    // Once when capturing began, and once for each change.
    assert_eq!(f.backend.qualities.lock().len(), 4);
}

#[tokio::test]
async fn clients_choose_the_frame_rate() {
    let f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    assert_eq!(client.video().await, (true, 1));
    // A repeated choice changes nothing, and neither does 45, which counts as automatic.
    for (fps, shown, rate, display_gen) in [
        (120, None, 120, 2),
        (30, None, 30, 3),
        (60, None, 60, 4),
        // What the display shows, but no less than 60 and no more than 120.
        (AUTO_FPS, Some(90), 90, 5),
        (30, Some(144), 30, 6),
        (AUTO_FPS, Some(144), 120, 7),
        (30, Some(24), 30, 8),
        (AUTO_FPS, Some(24), 60, 9),
    ] {
        *f.backend.refresh_rate.lock() = shown;
        for _ in 0..2 {
            client.send(ControlMessage::SetTargetFps { fps }).await;
        }
        assert_eq!(client.video().await, (true, display_gen));
        assert_eq!(f.backend.rates.lock().last(), Some(&rate));
    }
    client.send(ControlMessage::SetTargetFps { fps: 45 }).await;
    client.sync().await;
    client.send(ControlMessage::RequestKeyframe).await;
    assert_eq!(client.video().await, (true, 10));
    // It starts as automatic, for a display that doesn't say.
    let rates = [60, 120, 30, 60, 90, 30, 120, 30, 60];
    assert_eq!(*f.backend.rates.lock(), rates);
}

#[tokio::test]
async fn clients_limit_the_bitrate() {
    let f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    assert_eq!(client.video().await, (true, 1));
    // A repeated choice changes nothing, and neither does more than the most there is.
    for (limits, display_gen) in [([10, 10], 2), ([100, u32::MAX], 3), ([0, 0], 4)] {
        for mbps in limits {
            client.send(ControlMessage::SetBitrateLimit { mbps }).await;
        }
        client.sync().await;
        assert_eq!(client.video().await, (true, display_gen));
    }
    client.send(ControlMessage::RequestKeyframe).await;
    assert_eq!(client.video().await, (true, 5));
}

#[tokio::test]
async fn displays_match_the_client_and_always_get_their_own_resolution_back() {
    let mut f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    let id = session_id(&mut f).await;
    let log = || std::mem::take(&mut f.backend.widths.lock().log);
    let prefer = |width, height| ControlMessage::SetPreferredResolution { width, height };
    let changed = async |client: &mut Client, id: &str, width| {
        let shown = loop {
            if let ControlMessage::DisplayChanged { display } = client.control().await {
                break display;
            }
        };
        assert_eq!(shown, display(id, width));
    };
    changed(&mut client, "one", 64).await;

    client.send(prefer(256, 48)).await;
    changed(&mut client, "one", 256).await;
    while client.video().await != (true, 2) {}
    // A new size doesn't go through the display's own one.
    client.send(prefer(512, 48)).await;
    changed(&mut client, "one", 512).await;
    let both = [
        "one 256", "two 256", "one 512", "one back", "two 512", "two back",
    ];
    assert_eq!(log(), both);

    // The other display matches already, and switching changes neither.
    for (id, width) in [("two", 512), ("one", 512), ("two", 512)] {
        let display_id = id.into();
        client
            .send(ControlMessage::SelectDisplay { display_id })
            .await;
        changed(&mut client, id, width).await;
    }
    assert_eq!(log(), [""; 0]);
    // When one goes or comes back, the system may have undone the others too.
    *f.backend.unplugged.lock() = true;
    changed(&mut client, "one", 512).await;
    assert_eq!(log(), ["two back", "one 512", "one back"]);
    *f.backend.unplugged.lock() = false;
    while f.backend.widths.lock().log.len() < 3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(log(), ["one 512", "one back", "two 512"]);

    // Only while the host's user allows input.
    let input = false;
    f.host
        .set_session_permissions(id, SessionPermissions { input, ..ALL });
    changed(&mut client, "one", 64).await;
    client.send(prefer(256, 48)).await;
    client.sync().await;
    let sorted = || {
        let mut log = log();
        log.sort();
        log
    };
    assert_eq!(sorted(), ["one back", "two back"]);
    f.host.set_session_permissions(id, ALL);
    changed(&mut client, "one", 256).await;

    client.send(prefer(0, 0)).await;
    changed(&mut client, "one", 64).await;
    assert_eq!(sorted(), ["one 256", "one back", "two 256", "two back"]);

    // The connection breaks without a goodbye.
    client.send(prefer(256, 48)).await;
    changed(&mut client, "one", 256).await;
    drop(client);
    let restored = async {
        while !f.backend.widths.lock().now.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(5), restored).await.unwrap();

    // The host stops.
    let (mut client, _) = Client::paired(&f).await;
    client.send(prefer(256, 48)).await;
    changed(&mut client, "one", 64).await;
    changed(&mut client, "one", 256).await;
    f.host.shutdown().await;
    assert!(f.backend.widths.lock().now.is_empty());
}

#[tokio::test]
async fn clipboard_goes_both_ways_without_echo() {
    let f = start().await;
    let old = ClipboardContent::Text("copied before anyone connected".into());
    f.backend.clipboard.send_replace(Some(old));
    let (mut a, _) = Client::paired(&f).await;
    let (mut b, _) = Client::paired(&f).await;
    for client in [&mut a, &mut b] {
        let first = client.control().await;
        assert!(matches!(first, ControlMessage::DisplayChanged { .. }));
    }
    let update = |sequence, text: &str| ControlMessage::ClipboardUpdate {
        sequence,
        content_hash: content_sha256(text.as_bytes()),
        content: ClipboardContent::Text(text.into()),
    };
    let copy = |text: &str| {
        let content = ClipboardContent::Text(text.into());
        f.backend.clipboard.send_replace(Some(content));
    };

    // Copied on the host: both get it, and what was there before stays private.
    copy("from the host");
    assert_eq!(a.control().await, update(1, "from the host"));
    assert_eq!(b.control().await, update(1, "from the host"));

    // From one client: applied, and passed on to the other one only.
    a.send(update(9, "from a")).await;
    assert_eq!(b.control().await, update(2, "from a"));
    assert_eq!(
        *f.backend.done.lock(),
        ["wake", "wake", r#"Text("from a")"#]
    );

    // The next thing `a` hears of is something else.
    copy("from a");
    copy("more from the host");
    assert_eq!(a.control().await, update(2, "more from the host"));
    assert_eq!(b.control().await, update(3, "more from the host"));
}

async fn start_at(dir: &Path, ip: Ipv4Addr, port: u16) -> Result<HostHandle, HostError> {
    let mut config = HostConfig::new(dir.into(), mpsc::channel(1).0);
    config.bind_addr = (ip, port).into();
    config.advertise = false;
    config.device_name = "Desk".into();
    config.backend = Arc::new(TestBackend::default());
    HostServer::start(config).await
}

/// Starts a host at `ip`, and checks who can have its port during and after its life.
async fn check_port_is_exclusive_until_shutdown(ip: Ipv4Addr) {
    let dir = tempfile::tempdir().unwrap();
    let host = start_at(dir.path(), ip, 0).await.unwrap();
    let port = host.status().bind_addr.port();
    let client = connect_to(&host, (Ipv4Addr::LOCALHOST, port).into()).await;
    if ip.is_unspecified() && std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
        connect_to(&host, (Ipv6Addr::LOCALHOST, port).into()).await;
    }
    let (before, _) = Client::paired_with(&host).await;

    let taken = start_at(dir.path(), ip, port).await.err();
    let taken = taken.expect("the port is taken");
    assert!(matches!(taken, HostError::Bind { .. }), "{taken}");
    // Sharing can resume at once, even if a client has not hung up yet.
    host.shutdown().await;
    let again = start_at(dir.path(), ip, port).await.unwrap();
    let (after, _) = Client::paired_with(&again).await;
    // Includes QUIC, unless Windows reserves this port for UDP.
    assert_eq!(after.1, before.1);
    again.shutdown().await;
    drop(client);
}

#[tokio::test]
async fn a_port_is_exclusive_until_shutdown() {
    check_port_is_exclusive_until_shutdown(Ipv4Addr::LOCALHOST).await;
}

#[tokio::test]
#[ignore = "binds unspecified address; triggers Windows Firewall locally"]
async fn an_unspecified_address_covers_ipv4_and_ipv6() {
    check_port_is_exclusive_until_shutdown(Ipv4Addr::UNSPECIFIED).await;

    // As a program that only knows IPv4 does.
    #[cfg(windows)]
    {
        let other = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = other.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let host = start_at(dir.path(), Ipv4Addr::UNSPECIFIED, port).await;
        assert!(host.is_err());
    }
}

/// The real thing: this machine's displays, through its encoder and the client's decoder.
#[tokio::test]
#[ignore = "needs a desktop that is not locked"]
async fn live_backend_streams_every_display() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = HostConfig::new(dir.path().into(), mpsc::channel(1).0);
    config.bind_addr = ([127, 0, 0, 1], 0).into();
    config.device_name = "Desk".into();
    config.backend = Arc::new(LiveHostBackend::new());
    let displays = config.backend.displays().unwrap();
    let host = HostServer::start(config).await.unwrap();
    let (mut client, _) = Client::paired_with(&host).await;
    let live = Capabilities::AUTO_FOLLOW
        | Capabilities::CLIPBOARD
        | Capabilities::HW_ENCODE
        | Capabilities::GAME_MODE
        | Capabilities::FULL_HOTKEY_CAPTURE
        | Capabilities::AUDIO
        | Capabilities::HOST_AUDIO_MUTE
        | Capabilities::HOST_CURSOR;
    assert!(client.1.contains(live));

    let mut decoder = iris_decode::video::create_default_decoder();
    for (i, display) in displays.iter().enumerate() {
        let started = Instant::now();
        if i > 0 {
            let display_id = display.id.clone();
            client
                .send(ControlMessage::SelectDisplay { display_id })
                .await;
        }
        let changed = ControlMessage::DisplayChanged {
            display: display.clone(),
        };
        assert_eq!(client.control().await, changed);
        let mut first = true;
        while started.elapsed() < Duration::from_millis(2500) {
            let Ok(message) = timeout(Duration::from_millis(500), client.next()).await else {
                continue; // a still display
            };
            let data = match message.expect("the host hung up") {
                Message::Binary(data) => data,
                Message::Text(text) => {
                    println!("{text}");
                    continue;
                }
                _ => continue,
            };
            let BinaryFrame::Video {
                keyframe,
                data,
                display_gen,
                timestamp_us,
                codec: VideoCodec::H264,
            } = BinaryFrame::decode(data).unwrap()
            else {
                panic!("not video");
            };
            assert_eq!((keyframe, display_gen), (first, i as u32 + 1));
            let picture = decoder
                .decode(&data, timestamp_us, display_gen, keyframe)
                .unwrap()
                .expect("a picture for every packet");
            if std::mem::take(&mut first) {
                let (w, h) = (picture.width, picture.height);
                println!("{}: {w}x{h} after {:?}", display.id, started.elapsed());
                let bgra = picture.buffer.into_packed_bgra(w).unwrap();
                let black = bgra.chunks(4).all(|p| p[..3].iter().all(|&c| c < 8));
                assert!(!black, "a black picture");
            }
        }
        assert!(!first, "no video from {}", display.id);
    }
    host.shutdown().await;
}

/// Attaches QUIC to the session with this token, or returns the host's refusal.
async fn attach(host: &HostHandle, token: &str) -> Result<quinn::Connection, String> {
    let mut tls = tls_config(host);
    tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    let config = quinn::ClientConfig::new(Arc::new(crypto));
    let endpoint = quinn::Endpoint::client((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
    let connection = endpoint
        .connect_with(config, host.status().bind_addr, "iris")
        .unwrap()
        .await
        .unwrap();
    let (mut send, mut answer) = connection.open_bi().await.unwrap();
    send.write_all(token.as_bytes()).await.unwrap();
    send.finish().unwrap();
    match answer.read_to_end(16).await {
        Ok(answer) => assert_eq!(answer, QUIC_ATTACHED),
        Err(e) => return Err(e.to_string()),
    }
    Ok(connection)
}

/// The next frame that comes over QUIC, and whether it was a datagram.
async fn quic_frame(connection: &quinn::Connection) -> (BinaryFrame, bool) {
    let next = async {
        tokio::select! {
            datagram = connection.read_datagram() => (datagram.unwrap(), true),
            stream = connection.accept_uni() => {
                (stream.unwrap().read_to_end(1 << 20).await.unwrap().into(), false)
            }
        }
    };
    let (data, datagram) = timeout(Duration::from_secs(10), next).await.unwrap();
    (BinaryFrame::decode(data).unwrap(), datagram)
}

#[tokio::test]
async fn media_moves_to_quic_and_back() {
    let f = start().await;
    let (mut client, token) = Client::paired_as(&f.host, Capabilities::AUDIO).await;
    assert_eq!(client.video().await, (true, 1));
    let mode = InputMode::Game;
    client.send(ControlMessage::SetInputMode { mode }).await;
    client.sync().await;

    let refused = attach(&f.host, "not a token").await;
    assert!(refused.is_err());

    // Ends once by the client's message, and once with the connection.
    let sound = f.backend.audio.lock().pop().unwrap();
    for (round, display_gen) in [(0, 2), (1, 4)] {
        let quic = attach(&f.host, &token).await.unwrap();
        let (frame, datagram) = quic_frame(&quic).await;
        assert!(
            matches!(frame, BinaryFrame::Video { keyframe: true, display_gen: g, .. }
                if g == display_gen),
            "{frame:?}"
        );
        assert!(!datagram);

        // The second is too large for a datagram, as PCM is.
        for (length, fits) in [(5, true), (4000, false)] {
            let packet = BinaryFrame::Audio {
                timestamp_us: 7,
                data: vec![1; length].into(),
            };
            sound.send(packet.clone()).await.unwrap();
            assert_eq!(quic_frame(&quic).await, (packet, fits));
        }

        let mouse = |dx| {
            let mut buffer = Default::default();
            BinaryFrame::MouseRelative { dx, dy: 0 }.encode(&mut buffer);
            buffer.freeze()
        };
        let moved = |dx: i32| {
            let event = InputEvent::MouseMoveRel { dx, dy: 0 };
            let event = format!("one: {event:?}");
            f.backend.done.lock().contains(&event)
        };
        quic.send_datagram(mouse(10 + round)).unwrap();
        let mut stream = quic.open_uni().await.unwrap();
        stream.write_all(&mouse(20 + round)).await.unwrap();
        stream.finish().unwrap();
        eventually(|| moved(10 + round) && moved(20 + round)).await;

        if round == 0 {
            let transport = MediaTransport::Tcp;
            client
                .send(ControlMessage::SetMediaTransport { transport })
                .await;
        } else {
            quic.close(0u32.into(), b"");
        }
        // Nothing came over TCP meanwhile.
        assert_eq!(client.video().await, (true, display_gen + 1));
        timeout(Duration::from_secs(5), quic.closed())
            .await
            .expect("QUIC goes on");
    }

    // The connection and the token end with the session.
    let quic = attach(&f.host, &token).await.unwrap();
    drop(client);
    timeout(Duration::from_secs(5), quic.closed())
        .await
        .expect("QUIC outlives the session");
    assert!(attach(&f.host, &token).await.is_err());
}

#[tokio::test]
async fn hosts_whose_udp_port_is_taken_use_tcp() {
    let taken = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = taken.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let host = start_at(dir.path(), Ipv4Addr::LOCALHOST, port)
        .await
        .unwrap();
    let (mut client, _) = Client::paired_with(&host).await;
    assert!(!client.1.contains(Capabilities::QUIC_MEDIA));
    assert_eq!(client.video().await, (true, 1));
}

#[tokio::test]
async fn sound_goes_only_to_clients_that_take_it() {
    let f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    client.sync().await;
    assert!(f.backend.audio.lock().is_empty());

    let (mut client, _) = Client::paired_as(&f.host, Capabilities::AUDIO).await;
    let sound = BinaryFrame::Audio {
        timestamp_us: 7,
        data: vec![1, 2, 3, 4, 5].into(),
    };
    let sender = f.backend.audio.lock().pop().unwrap();
    sender.send(sound.clone()).await.unwrap();
    loop {
        if let Message::Binary(data) = client.next().await.expect("the host hung up") {
            let frame = BinaryFrame::decode(data).unwrap();
            if !matches!(frame, BinaryFrame::Video { .. }) {
                assert_eq!(frame, sound);
                break;
            }
        }
    }
    drop(client);
    // Which ends the capture.
    timeout(Duration::from_secs(5), sender.closed())
        .await
        .expect("still capturing");
}

#[tokio::test]
async fn speakers_come_back_when_the_last_viewer_leaves() {
    let f = start().await;
    let (mut a, _) = Client::paired(&f).await;
    let (mut b, _) = Client::paired(&f).await;
    a.send(ControlMessage::SetHostAudioMute { muted: true })
        .await;
    a.sync().await;
    let muting = || {
        let done = f.backend.done.lock();
        done.iter()
            .filter(|d| d.starts_with("muted"))
            .cloned()
            .collect::<Vec<_>>()
    };
    let viewers = async |count| {
        let left = async {
            while f.host.status().connected_clients != count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(5), left).await.unwrap();
    };
    drop(a);
    viewers(1).await;
    b.sync().await;
    assert_eq!(muting(), ["muted: true"]);
    drop(b);
    viewers(0).await;
    assert_eq!(muting(), ["muted: true", "muted: false"]);
}

/// The only test here that asks for it, because the guards of the whole process count.
#[tokio::test]
async fn the_host_stays_awake_while_a_viewer_asks_for_it() {
    let f = start().await;
    let (mut a, _) = Client::paired(&f).await;
    let (mut b, _) = Client::paired(&f).await;
    assert_eq!(KeepAwakeGuard::count(), 0);
    for (enabled, count) in [(true, 1), (true, 1), (false, 0), (true, 1)] {
        a.send(ControlMessage::SetKeepHostAwake { enabled }).await;
        a.sync().await;
        assert_eq!(KeepAwakeGuard::count(), count);
    }
    b.send(ControlMessage::SetKeepHostAwake { enabled: true })
        .await;
    b.sync().await;
    assert_eq!(KeepAwakeGuard::count(), 2);

    let guards = async |count| {
        let released = async {
            while KeepAwakeGuard::count() != count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(5), released).await.unwrap();
    };
    drop(a);
    guards(1).await;
    b.sync().await;
    assert_eq!(KeepAwakeGuard::count(), 1);
    drop(b);
    guards(0).await;
}

#[tokio::test]
async fn displays_are_black_only_while_an_allowed_viewer_asks_for_it() {
    let mut f = start().await;
    let ask = |enabled| ControlMessage::SetPrivacyScreen { enabled };

    // A host that can't goes on without it.
    let (mut old, _) = Client::paired(&f).await;
    assert!(!old.1.contains(Capabilities::PRIVACY_SCREEN));
    old.send(ask(true)).await;
    old.sync().await;
    drop(old);

    let screen = Arc::new(());
    *f.backend.privacy_screen.lock() = Some(screen.clone());
    // Without the two here.
    let black = || Arc::strong_count(&screen) - 2;
    while f.host.status().connected_clients != 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    while f.sessions.try_recv().is_ok() {}
    let (mut client, _) = Client::paired(&f).await;
    assert!(client.1.contains(Capabilities::PRIVACY_SCREEN));
    let id = session_id(&mut f).await;
    assert_eq!(black(), 0);
    for (enabled, count) in [(true, 1), (true, 1), (false, 0), (true, 1)] {
        client.send(ask(enabled)).await;
        client.sync().await;
        assert_eq!(black(), count);
    }

    let becomes = async |count| {
        let changed = async {
            while black() != count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(5), changed).await.unwrap();
    };
    let input = false;
    f.host
        .set_session_permissions(id, SessionPermissions { input, ..ALL });
    becomes(0).await;
    client.send(ask(true)).await;
    client.sync().await;
    assert_eq!(black(), 0);
    f.host.set_session_permissions(id, ALL);
    client.sync().await;
    assert_eq!(black(), 0);

    // The session may hear of the permission after the request.
    let allowed = async {
        while black() == 0 {
            client.send(ask(true)).await;
            client.sync().await;
        }
    };
    timeout(Duration::from_secs(5), allowed).await.unwrap();
    drop(client);
    becomes(0).await;
}

#[tokio::test]
async fn the_shortcut_at_the_host_ends_all_privacy_screens_and_tells_who_asked() {
    let f = start().await;
    let screen = Arc::new(());
    *f.backend.privacy_screen.lock() = Some(screen.clone());
    // Without the two here.
    let black = || Arc::strong_count(&screen) - 2;
    let (mut a, _) = Client::paired(&f).await;
    let (mut b, _) = Client::paired(&f).await;
    let (mut other, _) = Client::paired(&f).await;
    let ask = |enabled| ControlMessage::SetPrivacyScreen { enabled };
    for client in [&mut a, &mut b] {
        client.send(ask(true)).await;
        client.sync().await;
    }
    assert_eq!(black(), 2);

    f.backend.privacy_exit.lock().as_ref().unwrap()();
    for client in [&mut a, &mut b] {
        while client.control().await != ask(false) {}
    }
    assert_eq!(black(), 0);
    other.send(ControlMessage::Ping { client_ts_us: 1 }).await;
    loop {
        match other.control().await {
            ControlMessage::Pong { .. } => break,
            message => assert_ne!(message, ask(false)),
        }
    }

    a.send(ask(true)).await;
    a.sync().await;
    assert_eq!(black(), 1);
}

#[tokio::test]
async fn unpairing_ends_the_session_and_its_token() {
    let f = start().await;
    let (mut client, token) = Client::paired(&f).await;
    assert_eq!(
        http(&f.host, "GET /files/list", Some(&token), "").await.0,
        200
    );
    let id = &f.host.trust().list_trusted()[0].device_id;
    assert!(f.host.trust().remove_trusted(id).unwrap());
    while client.next().await.is_some() {}
    assert_eq!(
        http(&f.host, "GET /files/list", Some(&token), "").await.0,
        401
    );
}

#[tokio::test]
async fn a_revoked_client_is_cut_off_and_has_to_pair_again() {
    let mut f = start().await;
    let identity = DeviceIdentity::generate();
    let (key, id) = (identity.public_key(), identity.device_id().to_string());
    f.host.trust().add_trusted(&key, "laptop").unwrap();
    let (mut client, verdict) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    let token = verdict["session_token"].as_str().unwrap();
    let (mut other, _) = Client::paired(&f).await;

    assert!(f.host.revoke(&id).unwrap());
    let list = "GET /files/list";
    assert_eq!(http(&f.host, list, Some(token), "").await.0, 401);
    while client.next().await.is_some() {}
    let saved = TrustStore::load(f.dir.path()).unwrap();
    assert!(!saved.is_trusted(&key));
    other.sync().await;

    let (mut client, verdict) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    assert_eq!(verdict["status"], "pairing_required");
    client.send(ControlMessage::PairRequest).await;
    let prompt = timeout(Duration::from_secs(10), f.prompts.recv()).await;
    assert_eq!(prompt.unwrap().unwrap().device_id, id);
    assert!(!f.host.revoke(&id).unwrap());
}

#[tokio::test]
async fn a_blocked_client_is_cut_off_and_refused_without_asking_until_unblocked() {
    let mut f = start().await;
    let identity = DeviceIdentity::generate();
    let (key, id) = (identity.public_key(), identity.device_id().to_string());
    f.host.trust().add_trusted(&key, "laptop").unwrap();
    let (mut client, verdict) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    let token = verdict["session_token"].as_str().unwrap();
    let (mut other, _) = Client::paired(&f).await;

    f.host.block_client(&id, None).unwrap();
    let list = "GET /files/list";
    assert_eq!(http(&f.host, list, Some(token), "").await.0, 401);
    while client.next().await.is_some() {}
    other.sync().await;
    let blocked = f.host.list_blocked_clients();
    assert_eq!(
        (&*blocked[0].device_id, &*blocked[0].name),
        (&*id, "laptop")
    );

    // Also after a restart.
    f.host.shutdown().await;
    f = start_in(f.dir).await;
    assert_eq!(f.host.list_blocked_clients(), blocked);
    let trusted = f.host.trust().list_trusted();
    assert!(trusted.iter().all(|c| c.device_id != id));
    let (mut client, verdict) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    assert_eq!(verdict["status"], "rejected");
    assert!(client.is_closed().await);
    assert!(f.prompts.try_recv().is_err());

    assert!(f.host.unblock_client(&id).unwrap());
    assert!(!f.host.unblock_client(&id).unwrap());
    let (mut client, verdict) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    assert_eq!(verdict["status"], "pairing_required");
    client.send(ControlMessage::PairRequest).await;
    let prompt = timeout(Duration::from_secs(10), f.prompts.recv()).await;
    let prompt = prompt.unwrap().unwrap();
    assert_eq!(prompt.device_id, id);

    // Blocked while the user was being asked.
    f.host.block_client(&id, Some("laptop".into())).unwrap();
    prompt.responder.send(true).unwrap();
    let declined = ControlMessage::PairDecision { accepted: false };
    assert_eq!(client.control().await, declined);
    assert!(!f.host.trust().is_trusted(&key));
}

/// A host that apps can control, as the service is.
struct Service {
    host: Arc<HostHandle>,
    backend: Arc<TestBackend>,
    dir: tempfile::TempDir,
    running: tokio::task::JoinHandle<()>,
}

impl Service {
    async fn start() -> Self {
        Self::of(start().await).await
    }

    /// Shares only while an app wants it to, as remote unlock does.
    async fn requiring_app() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let files = FileAccess::Jailed(dir.path().join("files"));
        Self::of(start_requiring_app(dir, files, true).await).await
    }

    async fn of(f: Fixture) -> Self {
        let host = Arc::new(f.host);
        let (served, dir) = (host.clone(), f.dir.path().to_owned());
        let running = tokio::spawn(async move {
            control_ipc::serve(&served, &dir, f.prompts, f.sessions, false).await;
        });
        let descriptor = f.dir.path().join("control_ipc.json");
        eventually(|| descriptor.exists()).await;
        Self {
            host,
            backend: f.backend,
            dir: f.dir,
            running,
        }
    }

    /// Connects an app and reads what it is told first.
    async fn app(
        &self,
    ) -> (
        ControlIpcClient,
        Vec<ActiveSessionInfo>,
        Vec<PendingPairing>,
    ) {
        let mut app = ControlIpcClient::connect(self.dir.path()).await.unwrap();
        match heard(&mut app).await {
            ServiceMessage::Snapshot {
                sessions,
                pending_pairings,
                ..
            } => (app, sessions, pending_pairings),
            other => panic!("{other:?}"),
        }
    }

    /// An unknown client that has asked to pair.
    async fn stranger(&self, identity: &DeviceIdentity) -> Client {
        let (mut client, verdict) = Client::authenticate(&self.host, identity, CLIPBOARD).await;
        assert_eq!(verdict["status"], "pairing_required");
        client.send(ControlMessage::PairRequest).await;
        client
    }
}

async fn eventually(done: impl Fn() -> bool) {
    let wait = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(10), wait).await.unwrap();
}

async fn heard(app: &mut ControlIpcClient) -> ServiceMessage {
    let message = timeout(Duration::from_secs(10), app.receive()).await;
    message.expect("nothing was said").expect("hung up")
}

async fn asked(app: &mut ControlIpcClient) -> PendingPairing {
    match heard(app).await {
        ServiceMessage::PairingRequested(request) => request,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn apps_need_the_token_and_the_file_goes_with_the_host() {
    let service = Service::start().await;
    let path = service.dir.path().join("control_ipc.json");
    let descriptor: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let port = descriptor["port"].as_u64().unwrap() as u16;
    let token = descriptor["token"].as_str().unwrap();
    assert_eq!(token.len(), 64);

    let wrong = "0".repeat(64);
    for first in [
        format!(r#"{{"Auth":{{"token":"{wrong}"}}}}"#),
        r#"{"DisconnectSession":{"session_id":1}}"#.into(),
        "GET / HTTP/1.1".into(),
    ] {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(format!("{first}\n").as_bytes())
            .await
            .unwrap();
        let mut answer = Vec::new();
        let read = timeout(Duration::from_secs(4), stream.read_to_end(&mut answer));
        let _ = read.await.expect("still connected");
        assert!(answer.is_empty(), "{first}");
    }

    let (mut app, sessions, pending) = service.app().await;
    assert!(sessions.is_empty() && pending.is_empty());
    service.running.abort();
    assert_eq!(app.receive().await, None);
    eventually(|| !path.exists()).await;
}

#[tokio::test]
async fn an_app_sees_and_controls_the_sessions() {
    let service = Service::start().await;
    let (mut early, ..) = service.app().await;
    let (mut client, token) = Client::paired_with(&service.host).await;
    let ServiceMessage::SessionConnected(info) = heard(&mut early).await else {
        panic!("no session");
    };
    assert_eq!((&*info.device_name, info.permissions), ("test", ALL));
    let session_id = info.session_id;
    let (mut late, sessions, _) = service.app().await;
    assert_eq!(sessions, [info]);

    let list = "GET /files/list";
    let allowed = http(&service.host, list, Some(&token), "").await.0;
    assert_eq!(allowed, 200);
    let permissions = SessionPermissions {
        input: false,
        files: false,
        ..ALL
    };
    let set = AppMessage::SetSessionPermissions {
        session_id,
        permissions,
    };
    late.send(&set).await.unwrap();
    // Told once the change was made, because one task does both.
    let sessions = async {
        loop {
            let (_, sessions, _) = service.app().await;
            if sessions[0].permissions == permissions {
                return;
            }
        }
    };
    timeout(Duration::from_secs(10), sessions).await.unwrap();
    let refused = http(&service.host, list, Some(&token), "").await.0;
    assert_eq!(refused, 403);
    client.sync().await;
    service.backend.done.lock().clear();
    client.send(ControlMessage::SendSas).await;
    client.sync().await;
    assert!(!service.backend.done.lock().contains(&"sas".into()));

    late.send(&AppMessage::DisconnectSession { session_id })
        .await
        .unwrap();
    while client.next().await.is_some() {}
    let gone = ServiceMessage::SessionDisconnected { session_id };
    assert_eq!(heard(&mut early).await, gone);
    assert_eq!(heard(&mut late).await, gone);
}

#[tokio::test]
async fn an_app_answers_pairing_requests() {
    let service = Service::start().await;
    let [friend, stranger] = [(); 2].map(|_| DeviceIdentity::generate());
    let declined = ControlMessage::PairDecision { accepted: false };

    // Nobody to ask.
    let mut client = service.stranger(&friend).await;
    assert_eq!(client.control().await, declined);
    let verdict = client.text().await;
    assert_eq!(verdict["status"], "rejected");
    let reason = verdict["reason"].as_str().unwrap();
    assert!(reason.contains("open Iris on the host"), "{reason}");

    let (mut app, ..) = service.app().await;
    let mut client = service.stranger(&friend).await;
    let request = asked(&mut app).await;
    assert_eq!(request.public_key, friend.public_key());
    assert_eq!(request.device_name, "Laptop[2J");
    let (mut other, _, pending) = service.app().await;
    let request_id = request.request_id;
    assert_eq!(pending, [request]);
    let accepted = true;
    let answer = AppMessage::RespondPairing {
        request_id,
        accepted,
    };
    app.send(&answer).await.unwrap();
    let decision = ControlMessage::PairDecision { accepted };
    assert_eq!(client.control().await, decision);
    let cancelled = ServiceMessage::PairingCancelled { request_id };
    assert_eq!(heard(&mut other).await, cancelled);
    let saved = TrustStore::load(service.dir.path()).unwrap();
    assert!(saved.is_trusted(&friend.public_key()));
    drop((client, other));

    // The next messages may be about the friend's session.
    async fn next_request(app: &mut ControlIpcClient) -> PendingPairing {
        loop {
            if let ServiceMessage::PairingRequested(request) = heard(app).await {
                return request;
            }
        }
    }
    let mut client = service.stranger(&stranger).await;
    let request_id = next_request(&mut app).await.request_id;
    let accepted = false;
    let answer = AppMessage::RespondPairing {
        request_id,
        accepted,
    };
    app.send(&answer).await.unwrap();
    assert_eq!(client.control().await, declined);

    // The device gives up.
    let client = service.stranger(&stranger).await;
    let request_id = next_request(&mut app).await.request_id;
    drop(client);
    let cancelled = ServiceMessage::PairingCancelled { request_id };
    while heard(&mut app).await != cancelled {}

    // The last app closes.
    let mut client = service.stranger(&stranger).await;
    next_request(&mut app).await;
    drop(app);
    assert_eq!(client.control().await, declined);
    assert!(!service.host.trust().is_trusted(&stranger.public_key()));
}

#[tokio::test]
async fn an_app_renames_and_revokes_clients() {
    let service = Service::start().await;
    let identity = DeviceIdentity::generate();
    let (key, device_id) = (identity.public_key(), identity.device_id().to_string());
    service.host.trust().add_trusted(&key, "laptop").unwrap();
    let (mut app, ..) = service.app().await;
    let rename = AppMessage::RenameClient {
        device_id: device_id.clone(),
        name: "work laptop".into(),
    };
    app.send(&rename).await.unwrap();
    eventually(|| service.host.trust().list_trusted()[0].label == "work laptop").await;

    let (mut client, _) = Client::authenticate(&service.host, &identity, CLIPBOARD).await;
    let ServiceMessage::SessionConnected(info) = heard(&mut app).await else {
        panic!("no session");
    };
    let revoke = AppMessage::RevokeClient {
        device_id: device_id.clone(),
    };
    app.send(&revoke).await.unwrap();
    let error = None;
    let revoked = ServiceMessage::ClientRevoked { device_id, error };
    assert_eq!(heard(&mut app).await, revoked);
    assert!(!service.host.trust().is_trusted(&key));
    let saved = TrustStore::load(service.dir.path()).unwrap();
    assert!(!saved.is_trusted(&key));
    while client.next().await.is_some() {}
    let session_id = info.session_id;
    let gone = ServiceMessage::SessionDisconnected { session_id };
    assert_eq!(heard(&mut app).await, gone);

    let _client = service.stranger(&identity).await;
    assert_eq!(asked(&mut app).await.public_key, key);
}

#[tokio::test]
async fn an_app_blocks_and_unblocks_clients() {
    let service = Service::start().await;
    let identity = DeviceIdentity::generate();
    let (key, device_id) = (identity.public_key(), identity.device_id().to_string());
    service.host.trust().add_trusted(&key, "laptop").unwrap();
    let (mut app, ..) = service.app().await;
    let (mut client, _) = Client::authenticate(&service.host, &identity, CLIPBOARD).await;
    let ServiceMessage::SessionConnected(info) = heard(&mut app).await else {
        panic!("no session");
    };

    let block = AppMessage::BlockClient {
        device_id: device_id.clone(),
        name: "work laptop".into(),
    };
    app.send(&block).await.unwrap();
    let blocked = ServiceMessage::ClientBlocked {
        device_id: device_id.clone(),
        error: None,
    };
    assert_eq!(heard(&mut app).await, blocked);
    let saved = TrustStore::load(service.dir.path()).unwrap();
    assert!(saved.list_trusted().is_empty());
    assert_eq!(saved.list_blocked()[0].name, "work laptop");
    assert_eq!(service.host.list_blocked_clients(), saved.list_blocked());
    while client.next().await.is_some() {}
    let session_id = info.session_id;
    let gone = ServiceMessage::SessionDisconnected { session_id };
    assert_eq!(heard(&mut app).await, gone);
    let (_, verdict) = Client::authenticate(&service.host, &identity, CLIPBOARD).await;
    assert_eq!(verdict["status"], "rejected");

    let unblock = AppMessage::UnblockClient {
        device_id: device_id.clone(),
    };
    app.send(&unblock).await.unwrap();
    let error = None;
    let unblocked = ServiceMessage::ClientUnblocked { device_id, error };
    // The refused client was never asked about.
    assert_eq!(heard(&mut app).await, unblocked);
    let saved = TrustStore::load(service.dir.path()).unwrap();
    assert!(saved.list_blocked().is_empty());
    let _client = service.stranger(&identity).await;
    assert_eq!(asked(&mut app).await.public_key, key);
}

/// Tells the service to share or not, and waits until it does. Skips what else it says.
async fn set_sharing(app: &mut ControlIpcClient, enabled: bool) {
    app.send(&AppMessage::SetSharing { enabled }).await.unwrap();
    while heard(app).await != (ServiceMessage::SharingChanged { enabled }) {}
}

#[tokio::test]
async fn the_service_shares_only_while_an_app_wants_it_to() {
    let service = Service::requiring_app().await;
    let [friend, stranger] = [(); 2].map(|_| DeviceIdentity::generate());
    let trust = service.host.trust();
    trust.add_trusted(&friend.public_key(), "laptop").unwrap();
    let refused = async |identity: &DeviceIdentity| {
        let (_, verdict) = Client::authenticate(&service.host, identity, CLIPBOARD).await;
        assert_eq!(verdict["status"], "rejected");
        assert_eq!(verdict["reason"], "Sharing is paused on this host");
    };
    let streams = async || {
        let (mut client, verdict) = Client::authenticate(&service.host, &friend, CLIPBOARD).await;
        assert_eq!(verdict["status"], "accepted");
        client.video().await;
        let token = verdict["session_token"].as_str().unwrap().to_owned();
        (client, token)
    };
    let ended = async |mut client: Client, token: String| {
        while client.next().await.is_some() {}
        let list = http(&service.host, "GET /files/list", Some(&token), "").await;
        assert_eq!(list.0, 401);
    };

    refused(&friend).await;
    refused(&stranger).await;
    let mut app = ControlIpcClient::connect(service.dir.path()).await.unwrap();
    let ServiceMessage::Snapshot {
        sharing_enabled, ..
    } = heard(&mut app).await
    else {
        panic!("no snapshot");
    };
    assert_eq!(sharing_enabled, Some(false));
    // An app alone is not enough.
    refused(&friend).await;

    set_sharing(&mut app, true).await;
    let (client, token) = streams().await;
    let mut asking = service.stranger(&stranger).await;
    while !matches!(heard(&mut app).await, ServiceMessage::PairingRequested(_)) {}
    app.send(&AppMessage::SetSharing { enabled: false })
        .await
        .unwrap();
    ended(client, token).await;
    let declined = ControlMessage::PairDecision { accepted: false };
    assert_eq!(asking.control().await, declined);
    assert_eq!(
        asking.text().await["reason"],
        "Sharing is paused on this host"
    );
    refused(&friend).await;
    refused(&stranger).await;
    while !matches!(
        heard(&mut app).await,
        ServiceMessage::PairingCancelled { .. }
    ) {}

    // The app loses its connection for a moment, then crashes.
    set_sharing(&mut app, true).await;
    let (mut client, token) = streams().await;
    drop(app);
    let (app, ..) = service.app().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    client.sync().await;
    drop(app);
    ended(client, token).await;
    refused(&friend).await;

    let (mut app, ..) = service.app().await;
    set_sharing(&mut app, true).await;
    streams().await;
}

#[tokio::test]
async fn windows_are_protected_until_their_app_leaves() {
    // No real window has these.
    const WINDOWS: [usize; 2] = [0x7fff_fff1, 0x7fff_fff3];
    let service = Service::start().await;
    let known = protected_windows();
    let are_protected = |expected: [bool; 2]| {
        let known = known.borrow();
        WINDOWS.map(|id| known.contains(&id)) == expected
    };
    let (mut app, ..) = service.app().await;
    for handle in WINDOWS {
        let register = AppMessage::RegisterProtectedWindow { handle };
        app.send(&register).await.unwrap();
    }
    eventually(|| are_protected([true, true])).await;
    let handle = WINDOWS[0];
    let unregister = AppMessage::UnregisterProtectedWindow { handle };
    app.send(&unregister).await.unwrap();
    eventually(|| are_protected([false, true])).await;
    drop(app);
    eventually(|| are_protected([false, false])).await;
}

/// The ID of the session that has just started.
async fn session_id(f: &mut Fixture) -> u64 {
    match f.sessions.recv().await.unwrap() {
        HostSessionEvent::Connected(info) => info.session_id,
        other => panic!("{other:?}"),
    }
}

const ALL: SessionPermissions = SessionPermissions {
    input: true,
    clipboard: true,
    audio: true,
    files: true,
};

#[tokio::test]
async fn disconnecting_ends_one_session_and_keeps_its_client_from_coming_right_back() {
    let mut f = start().await;
    let identity = DeviceIdentity::generate();
    let key = identity.public_key();
    f.host.trust().add_trusted(&key, "work laptop").unwrap();
    let (mut a, verdict) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    let token = verdict["session_token"].as_str().unwrap();
    let Some(HostSessionEvent::Connected(info)) = f.sessions.recv().await else {
        panic!("no session");
    };
    assert_eq!(info.device_name, "work laptop");
    assert_eq!(info.device_id, identity.device_id().to_string());
    assert_eq!(info.permissions, ALL);
    let (mut b, b_token) = Client::paired(&f).await;
    let b_id = session_id(&mut f).await;
    assert_ne!(b_id, info.session_id);

    f.host.disconnect_session(info.session_id);
    let list = "GET /files/list";
    assert_eq!(http(&f.host, list, Some(token), "").await.0, 401);
    while a.next().await.is_some() {}
    assert_eq!(
        f.sessions.recv().await,
        Some(HostSessionEvent::Disconnected(info.session_id))
    );
    let (_, verdict) = Client::authenticate(&f.host, &identity, CLIPBOARD).await;
    assert_eq!(verdict["status"], "rejected");
    assert!(f.host.trust().is_trusted(&key));

    b.sync().await;
    assert_eq!(http(&f.host, list, Some(&b_token), "").await.0, 200);
    // Not the last session, and long gone.
    f.host.disconnect_session(info.session_id);
    b.sync().await;
    drop(b);
    assert_eq!(
        f.sessions.recv().await,
        Some(HostSessionEvent::Disconnected(b_id))
    );
}

#[tokio::test]
async fn input_can_be_turned_off_and_on() {
    let mut f = start().await;
    let (mut client, _) = Client::paired(&f).await;
    let id = session_id(&mut f).await;
    let (_, display_gen) = client.video().await;
    let key = |down| BinaryFrame::RawKey {
        hid_usage: HidUsage::LEFT_CTRL,
        down,
    };
    let done = || std::mem::take(&mut *f.backend.done.lock());
    client.send_frame(key(true)).await;
    client.sync().await;
    done();

    let input = false;
    f.host
        .set_session_permissions(id, SessionPermissions { input, ..ALL });
    client.send_frame(key(true)).await;
    let event = InputEvent::MouseMoveAbs {
        x: 0.5,
        y: 0.5,
        display_gen,
    };
    client.send(ControlMessage::InputEvent { event }).await;
    let event = InputEvent::TextInput { text: "x".into() };
    client.send(ControlMessage::InputEvent { event }).await;
    client.send(ControlMessage::SendSas).await;
    let action = HostAction::Restart;
    client.send(ControlMessage::HostAction { action }).await;
    client.sync().await;
    // The key that was held.
    let released = async {
        while f.backend.done.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(5), released).await.unwrap();
    assert_eq!(done(), ["one: ReleaseAllKeys"]);

    f.host.set_session_permissions(id, ALL);
    client.send(ControlMessage::SendSas).await;
    client.send(ControlMessage::HostAction { action }).await;
    client.send_frame(key(true)).await;
    client.sync().await;
    let raw_key = InputEvent::RawKey {
        hid_usage: HidUsage::LEFT_CTRL,
        down: true,
    };
    let expected = ["sas".into(), "Restart".into(), format!("one: {raw_key:?}")];
    assert_eq!(done(), expected);
}

#[tokio::test]
async fn gamepads_reach_the_injector_and_rumble_comes_back() {
    use GamepadCall::*;

    let mut f = start().await;
    let (mut client, token) = Client::paired(&f).await;
    let id = session_id(&mut f).await;
    let state = |left_trigger| GamepadState {
        buttons: gamepad_buttons::A,
        left_trigger,
        ly: i16::MAX,
        ..Default::default()
    };
    let gamepad = |index, state| BinaryFrame::Gamepad { index, state };
    let rumble = |index, low_freq| BinaryFrame::GamepadRumble {
        index,
        low_freq,
        high_freq: 0,
    };
    let calls = f.backend.gamepads.clone();
    let has = |call: GamepadCall| calls.lock().contains(&call);

    client.sync().await;
    assert_eq!(*calls.lock(), [], "plugged in before there was any input");
    client.send_frame(gamepad(4, state(9))).await;
    client.send_frame(gamepad(1, state(5))).await;
    assert_eq!(client.not_video().await, rumble(1, 5));
    assert_eq!(*calls.lock(), [Created, Update(1, state(5))]);

    let input = false;
    f.host
        .set_session_permissions(id, SessionPermissions { input, ..ALL });
    eventually(|| has(ReleaseAll)).await;
    client.send_frame(gamepad(1, state(6))).await;
    client.sync().await;
    f.host.set_session_permissions(id, ALL);
    client.sync().await;

    let quic = attach(&f.host, &token).await.unwrap();
    // The video that goes over QUIC first shows that rumble does too.
    quic_frame(&quic).await;
    for low_freq in [7, 0] {
        let mut buffer = Default::default();
        gamepad(0, state(low_freq)).encode(&mut buffer);
        quic.send_datagram(buffer.freeze()).unwrap();
        let expected = (rumble(0, low_freq.into()), true);
        assert_eq!(quic_frame(&quic).await, expected);
    }
    // Only the stop also goes the safe way.
    assert_eq!(client.not_video().await, rumble(0, 0));

    drop(client);
    eventually(|| has(Dropped)).await;
    let expected = [
        Created,
        Update(1, state(5)),
        ReleaseAll,
        Update(0, state(7)),
        Update(0, state(0)),
        Dropped,
    ];
    assert_eq!(*calls.lock(), expected);
}

#[tokio::test]
async fn the_clipboard_can_be_turned_off_and_on_for_one_session() {
    let mut f = start().await;
    let (mut a, _) = Client::paired(&f).await;
    let id = session_id(&mut f).await;
    let (mut b, _) = Client::paired(&f).await;
    for client in [&mut a, &mut b] {
        let first = client.control().await;
        assert!(matches!(first, ControlMessage::DisplayChanged { .. }));
    }
    let update = |sequence, text: &str| ControlMessage::ClipboardUpdate {
        sequence,
        content_hash: content_sha256(text.as_bytes()),
        content: ClipboardContent::Text(text.into()),
    };
    let copy = |text: &str| {
        let content = ClipboardContent::Text(text.into());
        f.backend.clipboard.send_replace(Some(content));
    };
    copy("one");
    assert_eq!(a.control().await, update(1, "one"));
    assert_eq!(b.control().await, update(1, "one"));

    let clipboard = false;
    f.host
        .set_session_permissions(id, SessionPermissions { clipboard, ..ALL });
    copy("secret");
    assert_eq!(b.control().await, update(2, "secret"));
    a.send(update(1, "from a")).await;
    // Answered next, so neither went through.
    a.send(ControlMessage::Ping { client_ts_us: 1 }).await;
    assert!(matches!(a.control().await, ControlMessage::Pong { .. }));
    let set = r#"Text("from a")"#;
    assert!(!f.backend.done.lock().iter().any(|d| d == set));

    // Also what was the last thing before.
    f.host.set_session_permissions(id, ALL);
    copy("one");
    assert_eq!(a.control().await, update(2, "one"));
    a.send(update(2, "from a")).await;
    a.sync().await;
    assert!(f.backend.done.lock().iter().any(|d| d == set));
}

#[tokio::test]
async fn sound_can_be_turned_off_and_on() {
    let mut f = start().await;
    let (mut client, _) = Client::paired_as(&f.host, Capabilities::AUDIO).await;
    let id = session_id(&mut f).await;
    let sender = f.backend.audio.lock().pop().unwrap();
    let play = |number| BinaryFrame::Audio {
        timestamp_us: number,
        data: vec![1].into(),
    };
    let audio = false;
    f.host
        .set_session_permissions(id, SessionPermissions { audio, ..ALL });
    // More than the channel holds, so it is still being emptied.
    for number in 0..20 {
        sender.send(play(number)).await.unwrap();
    }
    while sender.capacity() < sender.max_capacity() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    f.host.set_session_permissions(id, ALL);
    sender.send(play(20)).await.unwrap();
    loop {
        if let Message::Binary(data) = client.next().await.expect("the host hung up") {
            let frame = BinaryFrame::decode(data).unwrap();
            if !matches!(frame, BinaryFrame::Video { .. }) {
                assert_eq!(frame, play(20));
                break;
            }
        }
    }
}

#[tokio::test]
async fn a_microphone_plays_only_while_it_sends_and_sound_is_allowed() {
    let mut f = start().await;
    let (mut client, token) = Client::paired(&f).await;
    let id = session_id(&mut f).await;
    let mic = |sample| BinaryFrame::Mic {
        data: vec![sample, 0].into(),
    };
    let done = f.backend.mic.clone();
    let took = || std::mem::take(&mut *done.lock());
    client.sync().await;
    assert!(took().is_empty(), "opened before there was any sound");
    client.send_frame(mic(1)).await;
    client.send_frame(mic(2)).await;
    client.sync().await;
    assert_eq!(took(), ["open", "[1, 0]", "[2, 0]"]);

    let audio = false;
    f.host
        .set_session_permissions(id, SessionPermissions { audio, ..ALL });
    eventually(|| !done.lock().is_empty()).await;
    client.send_frame(mic(3)).await;
    client.sync().await;
    assert_eq!(took(), ["closed"]);

    f.host.set_session_permissions(id, ALL);
    let quic = attach(&f.host, &token).await.unwrap();
    let encoded = |sample| {
        let mut buffer = Default::default();
        mic(sample).encode(&mut buffer);
        buffer.freeze()
    };
    quic.send_datagram(encoded(4)).unwrap();
    eventually(|| done.lock().len() == 2).await;
    let mut stream = quic.open_uni().await.unwrap();
    stream.write_all(&encoded(5)).await.unwrap();
    stream.finish().unwrap();
    eventually(|| done.lock().len() == 3).await;
    assert_eq!(took(), ["open", "[4, 0]", "[5, 0]"]);

    // The client has turned it off.
    eventually(|| !done.lock().is_empty()).await;
    assert_eq!(took(), ["closed"]);
    client.send_frame(mic(6)).await;
    client.sync().await;
    drop(client);
    eventually(|| done.lock().len() == 3).await;
    assert_eq!(took(), ["open", "[6, 0]", "closed"]);
}

#[tokio::test]
async fn file_transfer_can_be_turned_off_and_on() {
    let mut f = start().await;
    let (_client, token) = Client::paired(&f).await;
    let id = session_id(&mut f).await;
    let (_other, other_token) = Client::paired(&f).await;
    let root = f.dir.path().join("files");
    // More than what fits in the buffers on the way.
    const SIZE: usize = 64 << 20;
    std::fs::write(root.join("big"), vec![0; SIZE]).unwrap();

    let mut download = connect(&f.host).await;
    let head = format!(
        "GET /files/download?path=big HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\n\r\n"
    );
    download.write_all(head.as_bytes()).await.unwrap();
    download.read_exact(&mut [0; 1024]).await.unwrap();
    let mut upload = connect(&f.host).await;
    let head = format!(
        "PUT /files/upload?path=new HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\nContent-Length: 10\r\n\r\nhello"
    );
    upload.write_all(head.as_bytes()).await.unwrap();
    let started = async {
        while std::fs::read_dir(&root).unwrap().count() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(5), started).await.unwrap();

    let files = false;
    f.host
        .set_session_permissions(id, SessionPermissions { files, ..ALL });
    let requests = [
        "GET /files/list",
        "GET /files/download?path=big",
        "PUT /files/upload?path=x",
    ];
    for request in requests {
        let answer = http(&f.host, request, Some(&token), "x").await;
        assert_eq!(answer.0, 403, "{request}");
    }
    let other = http(&f.host, requests[0], Some(&other_token), "").await;
    assert_eq!(other.0, 200);

    // What was running breaks off.
    let mut rest = Vec::new();
    let _ = download.read_to_end(&mut rest).await;
    assert!(rest.len() < SIZE / 2, "{}", rest.len());
    upload.write_all(b"world").await.unwrap();
    let mut answer = Vec::new();
    let _ = upload.read_to_end(&mut answer).await;
    assert!(answer.starts_with(b"HTTP/1.1 403"));
    assert!(!root.join("new").exists());

    f.host.set_session_permissions(id, ALL);
    assert_eq!(http(&f.host, requests[2], Some(&token), "x").await.0, 201);
}

#[tokio::test]
async fn files_need_a_token_and_stay_in_the_shared_folder() {
    let f = start().await;
    let (_client, token) = Client::paired(&f).await;
    let token = Some(token.as_str());
    let host = &f.host;
    let root = f.dir.path().join("files");
    std::fs::create_dir(root.join("sub")).unwrap();

    for request in [
        "GET /files/list",
        "GET /files/download?path=a.txt",
        "PUT /files/upload?path=a.txt",
    ] {
        assert_eq!(http(host, request, None, "x").await.0, 401, "{request}");
        assert_eq!(http(host, request, Some("no"), "x").await.0, 401);
    }

    let upload = "PUT /files/upload?path=sub/a%20b.txt";
    assert_eq!(http(host, upload, token, "hello").await.0, 201);
    assert_eq!(http(host, upload, token, "other").await.0, 409);
    let download = http(host, "GET /files/download?path=sub/a%20b.txt", token, "").await;
    assert_eq!(download, (200, "hello".into()), "the first upload is kept");

    let (_, list) = http(host, "GET /files/list?path=sub", token, "").await;
    let list: Value = serde_json::from_str(&list).unwrap();
    let entries = list["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "no temporary files: {entries:?}");
    assert_eq!(entries[0]["name"], "a b.txt");
    assert_eq!(entries[0]["size"], 5);
    assert_eq!(entries[0]["is_dir"], false);
    assert_eq!(entries[0]["path"], "sub/a b.txt");
    assert_eq!(list["current_path"], "sub");
    assert_eq!(list["parent_path"], ".");
    assert_eq!(list["shortcuts"], serde_json::json!([]));

    for (request, status) in [
        ("GET /files/download?path=../../etc/passwd", 403),
        ("GET /files/download?path=..%2Fidentity.key", 403),
        ("GET /files/download?path=/etc/passwd", 403),
        ("GET /files/list?path=..", 403),
        ("PUT /files/upload?path=../x", 403),
        ("PUT /files/upload?path=", 400),
        ("PUT /files/upload?path=missing/x", 404),
        ("GET /files/download?path=missing", 404),
        ("GET /files/download?path=sub", 400),
        ("GET /files/list?path=missing", 404),
    ] {
        assert_eq!(http(host, request, token, "x").await.0, status, "{request}");
    }
    assert!(!f.dir.path().join("x").exists());

    link(f.dir.path(), &root.join("out"));
    for request in [
        "GET /files/list?path=out",
        "GET /files/download?path=out/identity.key",
        "PUT /files/upload?path=out/x",
    ] {
        assert_eq!(http(host, request, token, "x").await.0, 403, "{request}");
    }
    let (_, list) = http(host, "GET /files/list", token, "").await;
    assert!(!list.contains("out"), "{list}");
}

#[tokio::test]
async fn full_access_reaches_the_whole_system() {
    let f = start_with(tempfile::tempdir().unwrap(), FileAccess::FullSystem).await;
    let (_client, token) = Client::paired(&f).await;
    let token = Some(token.as_str());
    let host = &f.host;
    let outside = tempfile::tempdir().unwrap();
    let text = |path: &Path| path.display().to_string();
    let url = |action: &str, path: &str| {
        let path: String = path.bytes().map(|b| format!("%{b:02x}")).collect();
        format!("{action}?path={path}")
    };
    let list = async |path: &str| {
        let request = url("GET /files/list", path);
        let (status, listing) = http(host, &request, token, "").await;
        assert_eq!(status, 200, "{path}: {listing}");
        serde_json::from_str::<Value>(&listing).unwrap()
    };

    for folder in ["b", "C"] {
        std::fs::create_dir(outside.path().join(folder)).unwrap();
    }
    let gone = tempfile::tempdir().unwrap();
    link(gone.path(), &outside.path().join("broken"));
    drop(gone);
    for name in ["Z.txt", "a.txt"] {
        let request = url("PUT /files/upload", &text(&outside.path().join(name)));
        assert_eq!(http(host, &request, token, "hello").await.0, 201);
        assert_eq!(http(host, &request, token, "other").await.0, 409);
        let request = url("GET /files/download", &text(&outside.path().join(name)));
        let kept = http(host, &request, token, "").await;
        assert_eq!(kept, (200, "hello".into()));
    }

    let here = list(&text(outside.path())).await;
    assert_eq!(here["current_path"], text(outside.path()));
    assert_eq!(here["parent_path"], text(outside.path().parent().unwrap()));
    let entries = here["entries"].as_array().unwrap();
    let names: Vec<_> = entries
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["b", "C", "a.txt", "Z.txt"]);
    assert_eq!(entries[0]["path"], text(&outside.path().join("b")));

    let top = list("").await;
    assert_eq!(top["parent_path"], Value::Null);
    let top_path = if cfg!(windows) { "" } else { "/" };
    assert_eq!(top["current_path"], top_path);
    assert_eq!(top["shortcuts"][0]["label"], "Drives");
    assert_eq!(top["shortcuts"][1]["label"], "Home");
    assert!(!top["entries"].as_array().unwrap().is_empty());

    for (action, path, status) in [
        ("GET /files/download", text(outside.path()), 400),
        ("GET /files/download", text(&outside.path().join("no")), 404),
        ("GET /files/list", text(&outside.path().join("no")), 404),
        ("PUT /files/upload", text(&outside.path().join("no/x")), 404),
        ("GET /files/list", "relative".into(), 400),
        ("PUT /files/upload", String::new(), 400),
    ] {
        let answer = http(host, &url(action, &path), token, "x").await;
        assert_eq!(answer.0, status, "{action} {path}");
    }
}

#[tokio::test]
async fn interrupted_upload_leaves_nothing() {
    let f = start().await;
    let (_client, token) = Client::paired(&f).await;
    let root = f.dir.path().join("files");
    let files = || std::fs::read_dir(&root).unwrap().count();
    let mut stream = connect(&f.host).await;
    let head = format!(
        "PUT /files/upload?path=a HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Bearer {token}\r\nContent-Length: 100\r\n\r\npart"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let settle = |wanted| async move {
        while files() != wanted {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let wait = Duration::from_secs(5);
    timeout(wait, settle(1)).await.expect("no temporary file");
    drop(stream);
    timeout(wait, settle(0)).await.expect("something was left");
}

/// A link to a folder that needs no special rights to make.
fn link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
}

/// Connects a paired client that wants only the cameras and the microphone.
async fn monitor(f: &Fixture) -> Client {
    let identity = DeviceIdentity::generate();
    let key = identity.public_key();
    f.host.trust().add_trusted(&key, "test").unwrap();
    let (mut client, verdict) =
        Client::authenticate(&f.host, &identity, Capabilities::CAMERA_MONITOR).await;
    assert_eq!(verdict["status"], "accepted");
    assert!(verdict.get("session_token").is_none_or(Value::is_null));
    client.send(ControlMessage::StartCameraMonitor).await;
    client
}

fn watch_cameras(ids: &[&str], listen_mic: bool) -> ControlMessage {
    ControlMessage::SetCameraMonitor {
        camera_ids: ids.iter().map(|id| id.to_string()).collect(),
        listen_mic,
    }
}

async fn refused_monitor(client: &mut Client) {
    let message = "Camera and microphone monitoring is disabled on this host.".into();
    assert_eq!(client.control().await, ControlMessage::Error { message });
    assert!(client.next().await.is_none());
}

#[tokio::test]
async fn cameras_and_microphone_stay_off_unless_the_host_allows_them() {
    let f = start().await;
    let mut client = monitor(&f).await;
    assert!(!client.1.contains(Capabilities::CAMERA_MONITOR));
    refused_monitor(&mut client).await;

    f.host.allow_camera_monitor(true);
    let mut client = monitor(&f).await;
    assert!(client.1.contains(Capabilities::CAMERA_MONITOR));
    let cameras = ["front", "back"].map(camera).into();
    assert_eq!(client.control().await, ControlMessage::Cameras { cameras });
    assert!(f.backend.recording().is_empty(), "on before anyone asked");
    client.send(watch_cameras(&["front"], true)).await;
    eventually(|| f.backend.recording().len() == 2).await;

    f.host.allow_camera_monitor(false);
    refused_monitor(&mut client).await;
    eventually(|| f.backend.recording().is_empty()).await;
}

#[tokio::test]
async fn a_monitor_gets_all_cameras_at_once_and_the_microphone() {
    let mut f = start().await;
    f.host.allow_camera_monitor(true);
    let mut client = monitor(&f).await;
    let Some(HostSessionEvent::Connected(session)) = f.sessions.recv().await else {
        panic!("the host's user was not told");
    };
    assert!(session.camera_monitor);
    assert!(matches!(
        client.control().await,
        ControlMessage::Cameras { .. }
    ));

    client
        .send(watch_cameras(&["back", "gone", "front"], true))
        .await;
    let small = Some((640, 480));
    let all = [("back", small), ("front", small), ("mic", None)];
    let all = all.map(|(name, max)| (name.to_string(), max));
    eventually(|| f.backend.recording() == all).await;
    for (name, data, expected) in [
        ("front", b"a", (0, true)),
        ("back", b"b", (1, true)),
        ("mic", b"c", (0, false)),
    ] {
        f.backend.take(name, data);
        let Some(Message::Binary(frame)) = client.next().await else {
            panic!("no frame of {name}");
        };
        let data = Bytes::from_static(data);
        let (index, is_camera) = expected;
        let expected = if is_camera {
            BinaryFrame::CameraFrame { index, jpeg: data }
        } else {
            BinaryFrame::HostMic { data }
        };
        assert_eq!(BinaryFrame::decode(frame).unwrap(), expected);
    }

    // One alone gets larger pictures.
    client.send(watch_cameras(&["back"], false)).await;
    let back = [("back".to_string(), Some((1280, 720)))];
    eventually(|| f.backend.recording() == back).await;

    // Nothing else works here.
    f.backend.done.lock().clear();
    let event = InputEvent::ReleaseAllKeys;
    client.send(ControlMessage::InputEvent { event }).await;
    client
        .send_frame(BinaryFrame::MouseRelative { dx: 1, dy: 1 })
        .await;
    client.send(ControlMessage::WakeDisplay).await;
    client.sync().await;
    assert!(f.backend.done.lock().is_empty());

    drop(client);
    eventually(|| f.backend.recording().is_empty()).await;
    let ended = HostSessionEvent::Disconnected(session.session_id);
    assert_eq!(f.sessions.recv().await, Some(ended));
}

#[tokio::test]
async fn the_hosts_user_can_mute_and_disconnect_a_monitor() {
    let mut f = start().await;
    f.host.allow_camera_monitor(true);
    let mut client = monitor(&f).await;
    let id = session_id(&mut f).await;
    assert!(matches!(
        client.control().await,
        ControlMessage::Cameras { .. }
    ));
    client.send(watch_cameras(&["front"], true)).await;
    eventually(|| f.backend.recording().len() == 2).await;

    let audio = false;
    f.host
        .set_session_permissions(id, SessionPermissions { audio, ..ALL });
    eventually(|| f.backend.recording().len() == 1).await;
    f.host.disconnect_session(id);
    assert!(client.next().await.is_none());
    eventually(|| f.backend.recording().is_empty()).await;
}

#[tokio::test]
async fn the_app_allows_the_cameras_of_a_service() {
    let service = Service::start().await;
    let mut app = ControlIpcClient::connect(service.dir.path()).await.unwrap();
    let ServiceMessage::Snapshot { camera_monitor, .. } = heard(&mut app).await else {
        panic!("no snapshot");
    };
    assert_eq!(camera_monitor, Some(false));
    for allowed in [true, false] {
        let message = AppMessage::AllowCameraMonitor { allowed };
        app.send(&message).await.unwrap();
        eventually(|| service.host.is_camera_monitor_allowed() == allowed).await;
    }
}
