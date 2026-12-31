//! The remote screen, input forwarding and the floating toolbar.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, ease_out_quint, prelude::*, px, rgb, rgba, Animation, AnimationExt, AnyElement,
    Bounds, Context, CursorStyle, Div, DragMoveEvent, ElementInputHandler, Empty, Entity,
    EntityInputHandler, EventEmitter, ExternalPaths, FocusHandle, FontFeatures, FontWeight,
    HitboxBehavior, HoverListenerMode, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection, Pixels, Point, Role,
    ScrollDelta, ScrollEvent, SharedString, Stateful, Subscription, Task, Toggled, UTF16Selection,
    Window,
};
use iris_host::KeepAwakeGuard;
use iris_input_capture::{CaptureMode, CapturedEvent};
use iris_proto::auth::DeviceIdentity;
use iris_proto::frame::BinaryFrame;
use iris_proto::protocol::{
    Capabilities, FollowMode, HostAction, InputEvent, MediaTransport, MouseButton, StreamQuality,
    VideoCodec, AUTO_BITRATE, AUTO_FPS, BITRATE_LIMITS, DEFAULT_TARGET_FPS, TARGET_FPS,
};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};

use crate::audio::Sound;
use crate::capture_bridge::{native_window, CaptureFailure, SessionCaptureBridge};
use crate::client::{ClientCommand, ClientEvent, ConnectOptions, ConnectedHost, IrisClient};
use crate::clipboard::{self, ClipboardSync, ClipboardSyncGuard, SharedGuard};
use crate::gamepad::{Rumble, SessionGamepads};
use crate::icons;
use crate::integration::{
    DecoderFactory, FileSession, FileTransferBridge, FrameReceiver, VideoError, VideoPicture,
};
use crate::keys::KeyForwarder;
use crate::mic::Microphone;
use crate::native_cursor::RemoteCursor;
use crate::recorder::{self, Recording, SharedRecording};
use crate::state::{
    codec_label, display_label, follow_mode_label, quality_label, transport_label, HostOs,
    HostSessionPrefs, MediaTransportPref, Rect, SessionHudState, Store, ToolbarMenu,
    VideoCodecPref,
};
use crate::toolbar_prefs::{
    fraction, snap_to_border, ToolbarEdge, ToolbarPrefs, ToolbarPrefsStore,
};
use crate::ui::{
    self, badge, banner, button, dot, icon, icon_button, muted, navigate_focus, notice, segment,
    segments, switch, theme, title_and_detail, with_tooltip, ButtonKind,
};
use crate::views::devices::SessionTarget;
use crate::views::files_drawer::{self, FilesDrawer};

const ESCAPE_CHORD: &str = "Ctrl+Alt+Shift+G";
/// Hosts with more displays get a menu instead of a button for each.
const MAX_MONITOR_PILLS: usize = 6;
/// Encoded frames waiting for the decoder before the host is slowed down.
const EVENT_BUFFER: usize = 64;
/// Between keyframe requests. The wait doubles until a picture arrives.
const KEYFRAME_WAIT: Duration = Duration::from_secs(1);
const MAX_KEYFRAME_WAIT: Duration = Duration::from_secs(30);
const TOAST_TIME: Duration = Duration::from_secs(4);
/// How long the size has to stay before the host's displays follow it.
const RESIZE_WAIT: Duration = Duration::from_millis(400);
/// Between the ends of a border and the toolbar.
const TOOLBAR_MARGIN: f32 = 12.0;
/// With less room than this, the toolbar's menus have no labels.
const LABELS_WIDTH: f32 = 1100.0;
const MENU_WIDTH: f32 = 348.0;
const LINES_PER_NOTCH: f32 = 3.0;
const PIXELS_PER_NOTCH: f32 = 40.0;
const NO_QUIC: &str = "QUIC (UDP) unavailable — using TCP";

const BUTTONS: [(gpui::MouseButton, MouseButton); 5] = [
    (gpui::MouseButton::Left, MouseButton::Left),
    (gpui::MouseButton::Right, MouseButton::Right),
    (gpui::MouseButton::Middle, MouseButton::Middle),
    (
        gpui::MouseButton::Navigate(NavigationDirection::Back),
        MouseButton::Back,
    ),
    (
        gpui::MouseButton::Navigate(NavigationDirection::Forward),
        MouseButton::Forward,
    ),
];

/// Of the bar with the statistics.
const STATS_HEIGHT: f32 = 26.0;

/// What every session needs from the app.
pub struct SessionEnv {
    pub runtime: Handle,
    pub identity: DeviceIdentity,
    pub device_name: String,
    pub decoder: Option<DecoderFactory>,
    pub files: Option<Box<dyn FileTransferBridge>>,
    pub toolbar: Entity<ToolbarPrefsStore>,
    /// Keeps the preferences of each host.
    pub store: Store,
}

pub enum SessionEvent {
    Connected(ConnectedHost),
    Reconnecting,
    Ended,
}

pub fn session_title(host_name: &str) -> String {
    format!("Iris — {host_name}")
}

enum Phase {
    Connecting,
    AwaitingApproval {
        host_name: String,
        host_id: String,
    },
    Live,
    /// The link was lost. The last picture stays while the client keeps trying.
    Reconnecting {
        attempt: u32,
        reason: String,
    },
    Ended(String),
}

struct Toast {
    text: String,
    /// What was saved, which a click shows.
    file: Option<PathBuf>,
    _hide: Task<()>,
}

/// From the decoding and capture threads to the UI.
enum Update {
    Client(ClientEvent),
    /// Video or sound that cannot be played.
    MediaError(String),
    /// A file of the recording is complete, or why it has stopped.
    Recorded(Result<PathBuf, String>),
    /// The escape chord or focus loss. Captured input goes straight to the client.
    Capture(CapturedEvent),
}

/// What GPUI carries while the toolbar is dragged.
struct ToolbarGrip;

/// Where a drag has the toolbar for now.
struct ToolbarDrag {
    edge: ToolbarEdge,
    position: f32,
    /// From the start of the toolbar to the pointer, along the border.
    grab: f32,
}

pub struct SessionView {
    env: Rc<SessionEnv>,
    target: SessionTarget,
    phase: Phase,
    client: IrisClient,
    hud: SessionHudState,
    /// What the user chose for this host, loaded by the first `Connected`. The toolbar can differ:
    /// the escape chord and features that the host lacks change nothing here.
    prefs: Option<HostSessionPrefs>,
    /// The saved display, until the host lists its displays.
    wanted_display: Option<String>,
    /// As known when the session connected or the last menu was opened.
    host_os: Option<HostOs>,
    toolbar_drag: Option<ToolbarDrag>,
    /// As of the last frame.
    toolbar_bounds: Bounds<Pixels>,
    /// The centers of the buttons that open menus, as of the last frame.
    menu_buttons: HashMap<ToolbarMenu, Point<Pixels>>,
    /// Whether there is room for labels in the toolbar.
    labels: bool,
    capture: SessionCaptureBridge,
    capture_failure: Option<CaptureFailure>,
    gamepads: SessionGamepads,
    /// Says what the escape chord released or what was saved, until its timer ends.
    toast: Option<Toast>,
    /// Shows a saved file in the file manager.
    reveal: fn(&Path),
    /// How many pixels there are for the remote screen.
    pixels: (u32, u32),
    /// Will tell the host about them.
    resize: Option<Task<()>>,
    keys: KeyForwarder,
    /// Whether the window gets no key that the capture has sent, as on macOS. On Windows, one that
    /// the capture was too slow for can come twice.
    capture_hides_keys: bool,
    /// Text an IME or dead key is still composing.
    composing: String,
    pressed: Vec<MouseButton>,
    /// Has the focus while neither the screen nor a control does.
    focus: FocusHandle,
    /// Focus of the remote screen: keys go to the host only while it is set.
    screen_focus: FocusHandle,
    hud_focus: FocusHandle,
    input_active: bool,
    /// As of the last frame.
    fullscreen: bool,
    screen_area: Rect,
    /// The pointer is on the picture of the active window, as of its last move.
    over_picture: bool,
    /// Set while the pointer is on the picture and the host shows its own or hides it.
    hidden_cursor: Option<HiddenCursor>,
    remote_cursor: RemoteCursor,
    /// Over the picture. Stays as it is in game mode, see [`Self::sync_cursor`].
    cursor_style: CursorStyle,
    picture: Option<VideoPicture>,
    files: Option<Entity<FilesDrawer>>,
    file_session: Option<FileSession>,
    notice: Option<String>,
    /// Says whether syncing is on, also while there is no connection.
    clipboard_guard: SharedGuard,
    /// Set while live, if the host shares its clipboard.
    clipboard: Option<ClipboardSync>,
    /// Set while live, if the user wants this device's displays to stay on.
    keep_awake: Option<KeepAwakeGuard>,
    /// Followed by the thread that plays the sound.
    muted: Arc<AtomicBool>,
    /// Set while the host gets this device's microphone, with what waits for it to fail. Only the user
    /// turns it on, for one connection at a time.
    mic: Option<(Microphone, Task<()>)>,
    /// Goes on when the link is lost and comes back.
    recording: SharedRecording,
    _updates: Task<()>,
    _pictures: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SessionEvent> for SessionView {}

struct Connection {
    client: IrisClient,
    capture: SessionCaptureBridge,
    gamepads: SessionGamepads,
    updates: Task<()>,
    pictures: Task<()>,
}

impl SessionView {
    pub fn new(
        env: Rc<SessionEnv>,
        target: SessionTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let muted = Arc::default();
        let recording = SharedRecording::default();
        let connection = connect(&env, &target, &muted, &recording, window, cx);
        let mut view = Self::with_connection(env, target, muted, connection, window, cx);
        view.recording = recording;
        view
    }

    fn with_connection(
        env: Rc<SessionEnv>,
        target: SessionTarget,
        muted: Arc<AtomicBool>,
        connection: Connection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let screen_focus = cx.focus_handle();
        let subscriptions = vec![
            cx.on_focus(&screen_focus, window, Self::sync_focus),
            cx.on_blur(&screen_focus, window, Self::sync_focus),
            cx.observe_window_activation(window, Self::sync_focus),
            // The OS can take some time to change it, or do it on its own.
            cx.observe_window_bounds(window, |this, window, _| {
                this.fullscreen = window.is_fullscreen();
                this.save_fullscreen();
            }),
            cx.observe(&env.toolbar, |_, _, cx| cx.notify()),
            // Or it would reconnect whenever the computer wakes for a moment with its lid closed.
            cx.on_system_sleep({
                let view = cx.weak_entity();
                move |cx| {
                    let _ = view.update(cx, |this, _| this.client.send(ClientCommand::Disconnect));
                }
            }),
            // Not left to the release of the view, which waits for the OS to let go of the window.
            cx.on_window_closed({
                let (view, window) = (cx.weak_entity(), window.window_handle().window_id());
                move |cx, closed| {
                    if closed == window {
                        let _ = view.update(cx, |this, cx| this.closed(cx));
                    }
                }
            }),
        ];
        Self {
            env,
            target,
            phase: Phase::Connecting,
            client: connection.client,
            hud: SessionHudState::default(),
            prefs: None,
            wanted_display: None,
            host_os: None,
            toolbar_drag: None,
            toolbar_bounds: Bounds::default(),
            menu_buttons: HashMap::new(),
            labels: false,
            capture: connection.capture,
            capture_failure: None,
            gamepads: connection.gamepads,
            toast: None,
            reveal: recorder::reveal,
            pixels: (0, 0),
            resize: None,
            keys: KeyForwarder::default(),
            capture_hides_keys: cfg!(target_os = "macos"),
            composing: String::new(),
            pressed: Vec::new(),
            focus,
            screen_focus,
            hud_focus: cx.focus_handle().tab_stop(true),
            input_active: false,
            fullscreen: false,
            screen_area: Rect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            },
            over_picture: false,
            hidden_cursor: None,
            remote_cursor: RemoteCursor::default(),
            cursor_style: CursorStyle::default(),
            picture: None,
            files: None,
            file_session: None,
            notice: None,
            clipboard_guard: new_guard(true),
            clipboard: None,
            keep_awake: None,
            muted,
            mic: None,
            recording: SharedRecording::default(),
            _updates: connection.updates,
            _pictures: connection.pictures,
            _subscriptions: subscriptions,
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self.phase, Phase::Live)
    }

    pub fn target(&self) -> &SessionTarget {
        &self.target
    }

    fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let connection = connect(
            &self.env,
            &self.target,
            &self.muted,
            &self.recording,
            window,
            cx,
        );
        self.client = connection.client;
        self.capture = connection.capture;
        self.capture_failure = None;
        self.gamepads = connection.gamepads;
        self._updates = connection.updates;
        self._pictures = connection.pictures;
        self.phase = Phase::Connecting;
        self.hud = SessionHudState::default();
        self.prefs = None;
        self.wanted_display = None;
        self.notice = None;
        cx.notify();
    }

    fn handle_update(&mut self, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        match update {
            Update::Capture(CapturedEvent::EscapeChordTriggered)
                if self.hud.capture_mode() != CaptureMode::Disabled =>
            {
                self.release_input(window, cx);
            }
            // While active, this is a loss that `sync_focus` has handled and that is over.
            Update::Capture(CapturedEvent::FocusLost) if !self.input_active => {
                self.focus_lost(window, cx);
            }
            Update::Capture(_) => {}
            Update::MediaError(error) => self.notice = Some(error),
            Update::Recorded(saved) => self.recorded(saved, cx),
            Update::Client(event) => {
                self.hud.apply(&event);
                match event {
                    ClientEvent::AwaitingApproval { host_name, host_id } => {
                        self.phase = Phase::AwaitingApproval {
                            host_name,
                            host_id: host_id.to_string(),
                        };
                    }
                    ClientEvent::Connected(host) => self.connected(host, window, cx),
                    ClientEvent::Reconnecting { attempt, reason } => {
                        self.link_lost(attempt, reason, window, cx);
                    }
                    ClientEvent::DisplayList(_) => self.restore_display(),
                    ClientEvent::MouseGrabChanged(_) => self.follow_mouse_grab(window, cx),
                    ClientEvent::PrivacyScreenEnded => self.privacy_screen_ended(cx),
                    ClientEvent::CursorShape(shape) => self.remote_cursor.receive(shape),
                    ClientEvent::MediaTransport(_) => self.check_transport(),
                    ClientEvent::ClipboardUpdate(update) => {
                        if let Some(clipboard) = &self.clipboard {
                            clipboard.apply(update);
                        }
                    }
                    ClientEvent::Disconnected(reason) => {
                        self.ended(reason, cx);
                        self.focus.focus(window, cx);
                    }
                    _ => {}
                }
            }
        }
        cx.notify();
    }

    fn connected(&mut self, host: ConnectedHost, window: &mut Window, cx: &mut Context<Self>) {
        self.phase = Phase::Live;
        self.target.name = host.name.clone();
        window.set_window_title(&session_title(&host.name));
        // A later reconnect must reach this same host.
        self.target.pinned_cert = Some(host.cert_sha256);
        // After a lost link the session goes on as it was.
        let first = self.prefs.is_none();
        if first {
            let (store, address) = (&self.env.store, &self.target.address);
            // A saved host at an address that was new.
            if let Some(saved) = store
                .saved_address(address, &host.cert_sha256)
                .filter(|saved| saved != address)
            {
                let transport = store.load_host_prefs(&saved).media_transport;
                self.client
                    .send(ClientCommand::SetMediaTransport(transport));
                self.target.address = saved;
            }
        }
        self.host_os = self.env.store.host_os(&self.target.address);
        self.file_session = host
            .session_token
            .clone()
            .filter(|_| host.capabilities.contains(Capabilities::FILE_TRANSFER))
            .map(|token| FileSession {
                address: host.address.clone(),
                cert_sha256: host.cert_sha256,
                token,
            });
        if first {
            self.restore_prefs();
            self.match_resolution_soon(cx);
        }
        self.sync_keep_awake();
        // Otherwise the client tells once it has tried.
        if !host.capabilities.contains(Capabilities::QUIC_MEDIA) {
            self.check_transport();
        }
        // Another connection, so nothing is in sync yet.
        self.remote_cursor = RemoteCursor::default();
        self.clipboard_guard = new_guard(self.clipboard_enabled());
        self.clipboard = host
            .capabilities
            .contains(Capabilities::CLIPBOARD)
            .then(|| ClipboardSync::start(self.clipboard_guard.clone(), self.client.sender()));
        // The token of the connection before this one is void.
        self.files = None;
        if std::mem::take(&mut self.hud.files_open) {
            self.toggle_files(window, cx);
        }
        self.back_to_screen(window, cx);
        if first && self.hud.capture_hotkeys {
            self.sync_capture(window, cx);
        }
        cx.emit(SessionEvent::Connected(host));
    }

    /// Starts with what the user last chose for this host, as far as it can do that.
    fn restore_prefs(&mut self) {
        let prefs = self.env.store.load_host_prefs(&self.target.address);
        let capabilities = self.hud.capabilities;
        let has = |capability| capabilities.contains(capability);
        if has(Capabilities::AUTO_FOLLOW) {
            self.hud.follow_mode = prefs.follow_mode;
            self.client
                .send(ClientCommand::SetFollowMode(prefs.follow_mode));
        }
        self.hud.capture_hotkeys = prefs.capture_hotkeys && has(Capabilities::FULL_HOTKEY_CAPTURE);
        self.hud.auto_game_mode = prefs.auto_game_mode;
        self.hud.show_host_cursor = prefs.show_host_cursor;
        self.set_swap_ctrl_cmd(prefs.swap_ctrl_cmd);
        // A session starts without it.
        if prefs.show_host_cursor && has(Capabilities::HOST_CURSOR) {
            self.client.send(ClientCommand::SetShowHostCursor(true));
        }
        self.hud.video_codec = prefs.video_codec;
        // The client has had it since it was started.
        self.hud.media_transport = prefs.media_transport;
        // A session starts with H.264.
        let codec = prefs.video_codec.resolve(capabilities);
        if codec != VideoCodec::H264 {
            self.client.send(ClientCommand::SetVideoCodec(codec));
        }
        self.hud.stream_quality = prefs.stream_quality;
        // A session starts with this.
        if prefs.stream_quality != StreamQuality::Balanced && has(Capabilities::STREAM_QUALITY) {
            self.client
                .send(ClientCommand::SetStreamQuality(prefs.stream_quality));
        }
        // As with this.
        if prefs.target_fps != DEFAULT_TARGET_FPS && has(Capabilities::TARGET_FPS) {
            self.client
                .send(ClientCommand::SetTargetFps(prefs.target_fps));
        }
        // As with this.
        if prefs.bitrate_limit != AUTO_BITRATE && has(Capabilities::BITRATE_LIMIT) {
            self.client
                .send(ClientCommand::SetBitrateLimit(prefs.bitrate_limit));
        }
        self.hud.keep_client_awake = prefs.keep_client_awake;
        self.hud.keep_host_awake = prefs.keep_host_awake;
        // A session starts without it. The client remembers it for a host that lacks the feature,
        // which may come back from the lost link in a newer version.
        if prefs.keep_host_awake {
            self.client.send(ClientCommand::SetKeepHostAwake(true));
        }
        // Only to mute: other clients share the host's speakers and may have muted them.
        if prefs.host_audio_muted && has(Capabilities::HOST_AUDIO_MUTE) {
            self.hud.host_audio_muted = true;
            self.client.send(ClientCommand::SetHostAudioMute(true));
        }
        clipboard::lock(&self.clipboard_guard).enabled = prefs.clipboard_enabled;
        self.muted.store(prefs.audio_muted, Relaxed);
        self.wanted_display = prefs.display_id.clone();
        self.prefs = Some(prefs);
    }

    /// Tells users who insist on QUIC when it doesn't work.
    fn check_transport(&mut self) {
        let missing = self.hud.media_transport == MediaTransportPref::Quic
            && self.hud.active_transport == MediaTransport::Tcp;
        if missing {
            self.notice = Some(NO_QUIC.into());
        } else if self.notice.as_deref() == Some(NO_QUIC) {
            self.notice = None;
        }
    }

    fn restore_display(&mut self) {
        let Some(id) = self.wanted_display.take() else {
            return;
        };
        let streamed = self.hud.streamed_display().is_some_and(|d| d.id == id);
        if !streamed && self.hud.displays.iter().any(|d| d.id == id) {
            self.client.send(ClientCommand::SelectDisplay(id));
        }
    }

    fn change_prefs(&mut self, change: impl FnOnce(&mut HostSessionPrefs)) {
        let Some(prefs) = &mut self.prefs else {
            return;
        };
        change(prefs);
        match self.env.store.save_host_prefs(&self.target.address, prefs) {
            // The user removed this host meanwhile.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                self.notice = Some(format!(
                    "Could not save the settings for this host: {error}"
                ));
            }
            Ok(()) => {}
        }
    }

    fn shows_stats(&self) -> bool {
        self.prefs.as_ref().is_some_and(|prefs| prefs.show_stats)
    }

    fn toggle_stats(&mut self, cx: &mut Context<Self>) {
        self.change_prefs(|prefs| prefs.show_stats = !prefs.show_stats);
        cx.notify();
    }

    fn save_fullscreen(&mut self) {
        let fullscreen = self.fullscreen;
        if self
            .prefs
            .as_ref()
            .is_some_and(|prefs| prefs.fullscreen != fullscreen)
        {
            self.change_prefs(|prefs| prefs.fullscreen = fullscreen);
        }
    }

    /// Gives the pointer and keyboard back until the client has reconnected.
    fn link_lost(
        &mut self,
        attempt: u32,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.phase = Phase::Reconnecting { attempt, reason };
        self.sync_keep_awake();
        self.clipboard = None;
        // The connection may come back when the user no longer thinks of it.
        self.mic = None;
        self.leave_picture();
        self.sync_focus(window, cx);
        // Only the first time, so that Tab can reach the button.
        if attempt == 1 {
            self.focus.focus(window, cx);
        }
        cx.emit(SessionEvent::Reconnecting);
    }

    fn ended(&mut self, reason: String, cx: &mut Context<Self>) {
        self.phase = Phase::Ended(reason);
        self.sync_keep_awake();
        self.stop_capture();
        self.files = None;
        self.clipboard = None;
        self.mic = None;
        self.leave_picture();
        self.input_active = false;
        self.gamepads.set_active(false);
        self.forget_held();
        self.drop_picture(cx);
        self.stop_recording(cx);
        cx.emit(SessionEvent::Ended);
    }

    fn closed(&mut self, cx: &mut Context<Self>) {
        // For a change from before the preferences were loaded.
        self.save_fullscreen();
        self.ended("Closed".into(), cx);
        self.client.send(ClientCommand::Disconnect);
    }

    fn drop_picture(&mut self, cx: &mut gpui::App) {
        if let Some(picture) = self.picture.take() {
            picture.surface.drop_in(None, cx);
        }
    }

    fn show_picture(&mut self, picture: VideoPicture, window: &mut Window, cx: &mut Context<Self>) {
        // The last picture can arrive after the end of the session.
        if matches!(self.phase, Phase::Ended(_)) {
            return;
        }
        if let Some(old) = self.picture.replace(picture) {
            old.surface.drop_in(Some(window), cx);
        }
        cx.notify();
    }

    // Input

    fn send_input(&self, event: InputEvent) {
        if self.hud.view_only && event != InputEvent::ReleaseAllKeys {
            return;
        }
        self.client.send(ClientCommand::SendInput(event));
    }

    fn forget_held(&mut self) {
        self.keys.reset();
        self.pressed.clear();
        self.composing.clear();
    }

    /// Runs whenever the window or the remote screen gains or loses focus.
    fn sync_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Not left to `render`, which does not run for a minimized window.
        if !window.is_window_active() {
            self.leave_picture();
        }
        // Whatever has the focus in the window, because nothing here uses gamepads.
        self.gamepads.set_active(
            self.is_live()
                && window.is_window_active()
                && !self.hud.view_only
                && self.hud.capabilities.contains(Capabilities::GAMEPAD),
        );
        let active =
            self.is_live() && window.is_window_active() && self.screen_focus.is_focused(window);
        if active == self.input_active {
            return;
        }
        self.input_active = active;
        if let Err(failure) = self.capture.set_focused(active) {
            self.capture_failed(failure);
        }
        if active {
            self.join_mouse_grab(window, cx);
        } else {
            self.focus_lost(window, cx);
        }
        cx.notify();
    }

    /// Ends game mode, so coming back to the window does not lock the pointer by surprise. A click
    /// on the screen does. After a lost link, the user did not leave, so game mode comes back.
    fn focus_lost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hud.game_mode {
            if self.is_live() {
                self.hud.suppress_auto_game();
            }
            self.leave_game_mode(window, cx);
        } else {
            self.forget_held();
            self.send_input(InputEvent::ReleaseAllKeys);
        }
    }

    fn stop_capture(&mut self) {
        if self.hud.capture_mode() != CaptureMode::Disabled {
            self.hud.release_capture();
            self.forget_held();
            self.send_input(InputEvent::ReleaseAllKeys);
            self.client
                .send(ClientCommand::SetInputMode(self.hud.input_mode()));
        }
        self.capture.detach();
        self.toast = None;
    }

    /// Makes the capture and the host follow the toolbar's toggles.
    fn sync_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.forget_held();
        self.send_input(InputEvent::ReleaseAllKeys);
        self.client
            .send(ClientCommand::SetInputMode(self.hud.input_mode()));
        self.capture_failure = None;
        let mode = self.hud.capture_mode();
        if let Err(failure) = self.capture.set_mode(mode, native_window(window)) {
            self.capture_failed(failure);
        }
        // Not left to `render`, which does not run for a minimized window.
        self.sync_cursor(window);
        cx.notify();
    }

    fn capture_failed(&mut self, failure: CaptureFailure) {
        self.hud.release_capture();
        self.client
            .send(ClientCommand::SetInputMode(self.hud.input_mode()));
        self.capture_failure = Some(failure);
    }

    /// The escape chord: leaves game mode, or else gives all input back to this device and moves
    /// focus to the toolbar.
    fn release_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let released = match self.hud.capture_mode() {
            CaptureMode::GameMode => Some("Pointer Lock released"),
            CaptureMode::HotkeysOnly => Some("Hotkeys released"),
            CaptureMode::Disabled => None,
        };
        self.hud.escape_capture();
        self.sync_capture(window, cx);
        if let Some(released) = released {
            self.show_toast(format!("{released} — {ESCAPE_CHORD}"), cx);
        }
        if self.hud.capture_mode() == CaptureMode::Disabled {
            self.hud_focus.focus(window, cx);
        }
    }

    fn show_toast(&mut self, text: String, cx: &mut Context<Self>) {
        self.set_toast(text, None, cx);
    }

    fn saved(&mut self, what: &str, path: PathBuf, cx: &mut Context<Self>) {
        let text = format!("Saved {what}: {}", path.display());
        self.set_toast(text, Some(path), cx);
    }

    fn set_toast(&mut self, text: String, file: Option<PathBuf>, cx: &mut Context<Self>) {
        let hide = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST_TIME).await;
            let _ = this.update(cx, |this, cx| {
                this.toast = None;
                cx.notify();
            });
        });
        self.toast = Some(Toast {
            text,
            file,
            _hide: hide,
        });
        cx.notify();
    }

    fn take_screenshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.open_menu = None;
        self.back_to_screen(window, cx);
        cx.notify();
        let Some(surface) = self.picture.as_ref().map(|p| p.surface.clone()) else {
            return;
        };
        let saving = cx.background_executor().spawn(async move {
            recorder::save_screenshot(&surface.to_rgba()?, &recorder::screenshot_folder()?)
        });
        cx.spawn(async move |this, cx| {
            let saved = saving.await;
            let _ = this.update(cx, |this, cx| match saved {
                Ok(path) => this.saved("screenshot", path, cx),
                Err(error) => {
                    this.notice = Some(format!("Could not save the screenshot: {error}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn is_recording(&self) -> bool {
        recorder::lock(&self.recording).is_some()
    }

    fn toggle_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.open_menu = None;
        self.back_to_screen(window, cx);
        cx.notify();
        if self.is_recording() {
            return self.stop_recording(cx);
        }
        match recorder::recording_folder() {
            Ok(folder) => {
                *recorder::lock(&self.recording) = Some(Recording::new(folder));
                self.client.send(ClientCommand::RequestKeyframe);
            }
            Err(error) => self.recorded(Err(error), cx),
        }
    }

    /// Does not leave the end of the file to another thread, which would not outlast the app.
    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        let Some(recording) = recorder::lock(&self.recording).take() else {
            return;
        };
        match recording.finish() {
            Some(saved) => self.recorded(saved.map_err(|error| error.to_string()), cx),
            None => self.show_toast("Nothing was recorded".into(), cx),
        }
    }

    fn recorded(&mut self, saved: Result<PathBuf, String>, cx: &mut Context<Self>) {
        match saved {
            Ok(path) => self.saved("recording", path, cx),
            Err(error) => self.notice = Some(format!("Could not record: {error}")),
        }
    }

    fn toggle_hotkeys(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = !self.hud.capture_hotkeys;
        self.hud.capture_hotkeys = on;
        self.change_prefs(|prefs| prefs.capture_hotkeys = on);
        self.back_to_screen(window, cx);
        self.sync_capture(window, cx);
    }

    /// Starts over with nothing held on the host, so neither key stays down there.
    fn set_swap_ctrl_cmd(&mut self, on: bool) {
        self.forget_held();
        self.keys.swap_ctrl_cmd = on;
        self.capture.set_swap_ctrl_cmd(on, &self.client);
    }

    fn toggle_swap_ctrl_cmd(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = !self.keys.swap_ctrl_cmd;
        self.set_swap_ctrl_cmd(on);
        self.change_prefs(|prefs| prefs.swap_ctrl_cmd = on);
        self.back_to_screen(window, cx);
        cx.notify();
    }

    fn toggle_view_only(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.view_only = !self.hud.view_only;
        self.hud.game_mode = false;
        // Lets go of everything on the host, and ends or resumes the capture.
        self.sync_capture(window, cx);
        self.back_to_screen(window, cx);
        // The focus may not have changed.
        self.sync_focus(window, cx);
        self.join_mouse_grab(window, cx);
    }

    fn start_game_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.files = None;
        self.enter_game_mode(window, cx);
    }

    fn enter_game_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.enter_game_mode();
        self.back_to_screen(window, cx);
        self.sync_capture(window, cx);
    }

    fn leave_game_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.game_mode = false;
        self.sync_capture(window, cx);
    }

    /// Enters game mode with the game on the host, unless the user is busy elsewhere, and leaves
    /// it with the game. File transfers go on.
    fn follow_mouse_grab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.resume_at_new_grab(self.input_active);
        match self.hud.auto_game_change() {
            Some(true) if self.input_active => self.enter_game_mode(window, cx),
            Some(false) => self.leave_game_mode(window, cx),
            _ => {}
        }
    }

    /// Enters game mode for a grab that began before the user came to the screen. Not after a
    /// failed capture, which would fail again at every click.
    fn join_mouse_grab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.input_active
            && self.capture_failure.is_none()
            && self.hud.auto_game_change() == Some(true)
        {
            self.enter_game_mode(window, cx);
        }
    }

    fn toggle_auto_game_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = !self.hud.auto_game_mode;
        self.hud.auto_game_mode = on;
        self.change_prefs(|prefs| prefs.auto_game_mode = on);
        self.hud.resume_auto_game();
        self.back_to_screen(window, cx);
        self.join_mouse_grab(window, cx);
        cx.notify();
    }

    /// Gives the keyboard to the remote screen, once there is one.
    fn back_to_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        self.screen_focus.focus(window, cx);
        self.sync_focus(window, cx);
    }

    fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.open_menu = None;
        window.toggle_fullscreen();
        self.back_to_screen(window, cx);
        cx.notify();
    }

    /// Shortcuts that work wherever the focus is. Captured keys go to the host instead, except
    /// for the escape chord.
    fn shortcut(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control && modifiers.alt && modifiers.shift && event.keystroke.key == "f" {
            if !event.is_held {
                self.toggle_fullscreen(window, cx);
            }
            cx.stop_propagation();
        } else if event.keystroke.key == "escape"
            && self.hud.open_menu.is_some()
            && !self.screen_focus.is_focused(window)
        {
            self.hud.open_menu = None;
            self.back_to_screen(window, cx);
            cx.notify();
            cx.stop_propagation();
        }
    }

    /// Whether keys that reach the window go to the host. With hotkeys captured, they do if the
    /// capture missed them: macOS can withhold keys from it, for example while a program has
    /// secure keyboard entry on. In game mode, the host takes only physical keys.
    fn sends_window_keys(&self) -> bool {
        match self.hud.capture_mode() {
            CaptureMode::Disabled => true,
            CaptureMode::HotkeysOnly => self.capture_hides_keys,
            CaptureMode::GameMode => false,
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Tab and Enter belong to the host here, not to focus navigation.
        let modifiers = event.keystroke.modifiers;
        if modifiers.control && modifiers.alt && modifiers.shift && event.keystroke.key == "g" {
            self.release_input(window, cx);
            return cx.stop_propagation();
        }
        if !self.sends_window_keys() {
            // The capture sends physical keys. Any that also arrive here are duplicates.
            return cx.stop_propagation();
        }
        // AltGr reports modifiers although it types a character. While composing, every key
        // edits the composition.
        if event.prefer_character_input || !self.composing.is_empty() {
            return;
        }
        if let Some(inputs) = self.keys.key_down(&event.keystroke) {
            for input in inputs {
                self.send_input(input);
            }
            cx.stop_propagation();
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent, _: &mut Window, _: &mut Context<Self>) {
        if let Some(input) = self.keys.key_up(&event.keystroke) {
            self.send_input(input);
        }
    }

    fn modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if self.input_active && self.sends_window_keys() {
            for input in self.keys.modifiers_changed(event.modifiers) {
                self.send_input(input);
            }
        }
    }

    fn picture_rect(&self) -> Option<Rect> {
        let (width, height) = self.picture.as_ref()?.surface.size();
        self.screen_area.fit(width, height)
    }

    /// Returns whether the pointer is on the picture.
    fn send_pointer(&self, position: Point<Pixels>) -> bool {
        let (Some(rect), Some(picture)) = (self.picture_rect(), &self.picture) else {
            return false;
        };
        let dragging = !self.pressed.is_empty();
        let Some((x, y)) = rect.normalize(position.x.into(), position.y.into(), dragging) else {
            return false;
        };
        self.send_input(InputEvent::MouseMoveAbs {
            x,
            y,
            display_gen: picture.display_gen,
        });
        true
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.resume_auto_game();
        self.back_to_screen(window, cx);
        self.join_mouse_grab(window, cx);
        // Game mode reports clicks through the capture; the window sees them as well.
        if self.hud.game_mode || !self.send_pointer(event.position) {
            return;
        }
        if let Some(button) = remote_button(event.button) {
            if !self.pressed.contains(&button) {
                self.pressed.push(button);
            }
            self.send_input(InputEvent::MouseButton { button, down: true });
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        let Some(button) = remote_button(event.button) else {
            return;
        };
        if let Some(index) = self.pressed.iter().position(|b| *b == button) {
            self.send_pointer(event.position);
            self.pressed.remove(index);
            self.send_input(InputEvent::MouseButton {
                button,
                down: false,
            });
        }
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let (x, y) = (event.position.x.into(), event.position.y.into());
        let on_picture = self
            .picture_rect()
            .and_then(|rect| rect.normalize(x, y, false));
        // During a drag, `on_hover` would not say that the pointer left the screen.
        self.over_picture =
            on_picture.is_some() && window.is_window_active() && !cx.has_active_drag();
        self.sync_cursor(window);
        if !self.hud.game_mode {
            self.send_pointer(event.position);
        }
    }

    /// Makes this device's cursor what it has to be over the picture, or anywhere else its own.
    /// In game mode the capture hides it, and on macOS every change would show it again.
    fn sync_cursor(&mut self, window: &Window) {
        let in_video =
            self.hud.show_host_cursor && self.hud.capabilities.contains(Capabilities::HOST_CURSOR);
        let follow = self.over_picture && !in_video && !self.hud.game_mode;
        let hide = self.over_picture && in_video || follow && self.remote_cursor.is_hidden();
        if !hide {
            self.hidden_cursor = None;
        } else if self.hidden_cursor.is_none() {
            self.hidden_cursor = Some(HiddenCursor::new());
        }
        if follow {
            self.remote_cursor.apply(native_window(window));
        } else if !self.hud.game_mode {
            self.remote_cursor.clear();
        }
        if !self.hud.game_mode {
            self.cursor_style = self.remote_cursor.style();
        }
    }

    /// The next move over the picture changes the cursor again if need be.
    fn leave_picture(&mut self) {
        self.over_picture = false;
        self.hidden_cursor = None;
        if !self.hud.game_mode {
            self.remote_cursor.clear();
        }
    }

    fn scroll(&mut self, event: &ScrollEvent, _: &mut Window, _: &mut Context<Self>) {
        if !self.hud.game_mode && self.send_pointer(event.position) {
            let (dx, dy) = scroll_notches(event.delta, event.modifiers.shift);
            self.send_input(InputEvent::MouseScroll { dx, dy });
        }
    }

    fn clipboard_enabled(&self) -> bool {
        clipboard::lock(&self.clipboard_guard).enabled
    }

    fn toggle_clipboard(&mut self, cx: &mut Context<Self>) {
        let on = !self.clipboard_enabled();
        clipboard::lock(&self.clipboard_guard).enabled = on;
        self.change_prefs(|prefs| prefs.clipboard_enabled = on);
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        let muted = !self.muted.fetch_not(Relaxed);
        self.change_prefs(|prefs| prefs.audio_muted = muted);
        cx.notify();
    }

    fn toggle_mic(&mut self, cx: &mut Context<Self>) {
        if self.mic.take().is_none() {
            let (failed, mut failure) = mpsc::unbounded_channel();
            // Weak, because a sender would keep the session open.
            let commands = self.client.sender().downgrade();
            let mic = Microphone::start(commands, move |error| {
                let _ = failed.send(error);
            });
            let failure = cx.spawn(async move |this, cx| {
                if let Some(error) = failure.recv().await {
                    let _ = this.update(cx, |this, cx| {
                        this.mic = None;
                        this.notice = Some(error);
                        cx.notify();
                    });
                }
            });
            self.mic = Some((mic, failure));
        }
        cx.notify();
    }

    fn toggle_host_mute(&mut self, cx: &mut Context<Self>) {
        let muted = !self.hud.host_audio_muted;
        self.hud.host_audio_muted = muted;
        self.client.send(ClientCommand::SetHostAudioMute(muted));
        self.change_prefs(|prefs| prefs.host_audio_muted = muted);
        cx.notify();
    }

    fn set_follow_mode(&mut self, mode: FollowMode, cx: &mut Context<Self>) {
        self.hud.follow_mode = mode;
        self.client.send(ClientCommand::SetFollowMode(mode));
        self.change_prefs(|prefs| prefs.follow_mode = mode);
        cx.notify();
    }

    fn toggle_host_cursor(&mut self, cx: &mut Context<Self>) {
        let on = !self.hud.show_host_cursor;
        self.hud.show_host_cursor = on;
        self.leave_picture();
        self.client.send(ClientCommand::SetShowHostCursor(on));
        self.change_prefs(|prefs| prefs.show_host_cursor = on);
        cx.notify();
    }

    fn sync_keep_awake(&mut self) {
        if !self.is_live() || !self.hud.keep_client_awake {
            self.keep_awake = None;
        } else if self.keep_awake.is_none() {
            self.keep_awake = Some(KeepAwakeGuard::acquire());
        }
    }

    fn toggle_keep_client_awake(&mut self, cx: &mut Context<Self>) {
        let on = !self.hud.keep_client_awake;
        self.hud.keep_client_awake = on;
        self.sync_keep_awake();
        self.change_prefs(|prefs| prefs.keep_client_awake = on);
        cx.notify();
    }

    fn toggle_keep_host_awake(&mut self, cx: &mut Context<Self>) {
        let on = !self.hud.keep_host_awake;
        self.hud.keep_host_awake = on;
        self.client.send(ClientCommand::SetKeepHostAwake(on));
        self.change_prefs(|prefs| prefs.keep_host_awake = on);
        cx.notify();
    }

    fn privacy_screen_ended(&mut self, cx: &mut Context<Self>) {
        self.hud.privacy_screen = false;
        // So that a reconnect doesn't turn it on again.
        self.client.send(ClientCommand::SetPrivacyScreen(false));
        self.show_toast("Privacy screen turned off at the host".into(), cx);
    }

    fn toggle_privacy_screen(&mut self, cx: &mut Context<Self>) {
        let on = !self.hud.privacy_screen;
        self.hud.privacy_screen = on;
        self.client.send(ClientCommand::SetPrivacyScreen(on));
        cx.notify();
    }

    fn set_video_codec(&mut self, pref: VideoCodecPref, cx: &mut Context<Self>) {
        self.hud.video_codec = pref;
        let codec = pref.resolve(self.hud.capabilities);
        self.client.send(ClientCommand::SetVideoCodec(codec));
        self.change_prefs(|prefs| prefs.video_codec = pref);
        cx.notify();
    }

    fn set_media_transport(&mut self, pref: MediaTransportPref, cx: &mut Context<Self>) {
        self.hud.media_transport = pref;
        if self.notice.as_deref() == Some(NO_QUIC) {
            self.notice = None;
        }
        self.client.send(ClientCommand::SetMediaTransport(pref));
        self.change_prefs(|prefs| prefs.media_transport = pref);
        cx.notify();
    }

    fn set_stream_quality(&mut self, quality: StreamQuality, cx: &mut Context<Self>) {
        self.hud.stream_quality = quality;
        self.client.send(ClientCommand::SetStreamQuality(quality));
        self.change_prefs(|prefs| prefs.stream_quality = quality);
        cx.notify();
    }

    fn target_fps(&self) -> u32 {
        let prefs = self.prefs.as_ref();
        prefs.map_or(DEFAULT_TARGET_FPS, |prefs| prefs.target_fps)
    }

    fn set_target_fps(&mut self, fps: u32, cx: &mut Context<Self>) {
        self.client.send(ClientCommand::SetTargetFps(fps));
        self.change_prefs(|prefs| prefs.target_fps = fps);
        cx.notify();
    }

    fn set_bitrate_limit(&mut self, mbps: u32, cx: &mut Context<Self>) {
        self.client.send(ClientCommand::SetBitrateLimit(mbps));
        self.change_prefs(|prefs| prefs.bitrate_limit = mbps);
        cx.notify();
    }

    /// Whether the host's display is to have the resolution closest to this window.
    fn matches_resolution(&self) -> bool {
        self.hud
            .capabilities
            .contains(Capabilities::MATCH_RESOLUTION)
            && self.prefs.as_ref().is_some_and(|p| p.match_resolution)
    }

    fn toggle_match_resolution(&mut self, cx: &mut Context<Self>) {
        self.change_prefs(|prefs| prefs.match_resolution = !prefs.match_resolution);
        self.resize = None;
        if self.matches_resolution() {
            self.send_resolution();
        } else {
            self.client.send(ClientCommand::SetPreferredResolution {
                width: 0,
                height: 0,
            });
        }
        cx.notify();
    }

    fn send_resolution(&self) {
        let (width, height) = self.pixels;
        // Nothing has been drawn yet, or there is no room. The host would take it as an end.
        if width > 0 && height > 0 {
            self.client
                .send(ClientCommand::SetPreferredResolution { width, height });
        }
    }

    /// Tells the host the size once it has stayed the same for a moment.
    fn match_resolution_soon(&mut self, cx: &mut Context<Self>) {
        if !self.matches_resolution() {
            return;
        }
        self.resize = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESIZE_WAIT).await;
            let _ = this.update(cx, |this, _| this.send_resolution());
        }));
    }

    fn set_screen_area(&mut self, area: Rect, scale: f32, cx: &mut Context<Self>) {
        let pixels = |side: f32| (side * scale).round() as u32;
        let pixels = (pixels(area.width), pixels(area.height));
        self.screen_area = area;
        if std::mem::replace(&mut self.pixels, pixels) != pixels {
            self.match_resolution_soon(cx);
        }
    }

    fn host_action(&mut self, action: HostAction, window: &mut Window, cx: &mut Context<Self>) {
        self.client.send(ClientCommand::HostAction(action));
        self.hud.open_menu = None;
        self.back_to_screen(window, cx);
        cx.notify();
    }

    fn send_sas(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.client.send(ClientCommand::SendSas);
        self.hud.open_menu = None;
        self.back_to_screen(window, cx);
        cx.notify();
    }

    fn toggle_menu(&mut self, menu: ToolbarMenu, cx: &mut Context<Self>) {
        self.hud.open_menu = (self.hud.open_menu != Some(menu)).then_some(menu);
        self.host_os = self.env.store.host_os(&self.target.address);
        cx.notify();
    }

    /// The border the toolbar is at, and its position there.
    fn dock(&self, cx: &gpui::App) -> (ToolbarEdge, f32) {
        match &self.toolbar_drag {
            Some(drag) => (drag.edge, drag.position),
            None => {
                let prefs = self.env.toolbar.read(cx).prefs();
                (prefs.edge, prefs.position)
            }
        }
    }

    /// What the open file drawer covers.
    fn drawer_width(&self) -> f32 {
        if self.hud.files_open {
            files_drawer::WIDTH
        } else {
            0.
        }
    }

    /// Where along the border a menu goes, so that it is next to its button.
    fn menu_position(&self, menu: ToolbarMenu, edge: ToolbarEdge) -> Option<f32> {
        let center = self.menu_buttons.get(&menu.opened_by())?;
        let (center, length) = if edge.is_vertical() {
            (center.y, self.screen_area.height)
        } else {
            (center.x, self.screen_area.width - self.drawer_width())
        };
        let length = length - 2. * TOOLBAR_MARGIN;
        Some(fraction(f32::from(center) - TOOLBAR_MARGIN, length))
    }

    fn start_toolbar_drag(&mut self, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        let (edge, position) = self.dock(cx);
        self.hud.open_menu = None;
        let grab = pointer - self.toolbar_bounds.origin;
        self.toolbar_drag = Some(ToolbarDrag {
            edge,
            position,
            grab: if edge.is_vertical() { grab.y } else { grab.x }.into(),
        });
    }

    fn drag_toolbar(
        &mut self,
        event: &DragMoveEvent<ToolbarGrip>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The remote pointer stays where it is.
        cx.stop_propagation();
        let width = self.screen_area.width - self.drawer_width();
        let Some(drag) = &mut self.toolbar_drag else {
            return;
        };
        let (x, y) = (event.event.position.x.into(), event.event.position.y.into());
        let height = self.screen_area.height;
        let (edge, mut position) = snap_to_border(x, y, width, height);
        // Keeps the grip under the pointer. Around a corner the toolbar has another length, which
        // the next frame tells.
        if edge.is_vertical() == drag.edge.is_vertical() {
            let toolbar = self.toolbar_bounds.size;
            let (pointer, border, length) = if edge.is_vertical() {
                (y, height, toolbar.height)
            } else {
                (x, width, toolbar.width)
            };
            let free = border - 2.0 * TOOLBAR_MARGIN - f32::from(length);
            if free > 0.0 {
                position = fraction(pointer - drag.grab - TOOLBAR_MARGIN, free);
            }
        }
        (drag.edge, drag.position) = (edge, position);
        cx.notify();
    }

    fn drop_toolbar(&mut self, _: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ToolbarDrag { edge, position, .. }) = self.toolbar_drag.take() else {
            return;
        };
        let saved = self.env.toolbar.update(cx, |toolbar, cx| {
            let prefs = ToolbarPrefs {
                edge,
                position,
                ..toolbar.prefs()
            };
            toolbar.save(prefs, cx)
        });
        if let Err(error) = saved {
            self.notice = Some(format!("Could not save the toolbar's position: {error}"));
        }
        self.back_to_screen(window, cx);
        cx.notify();
    }

    // Rendering

    fn status(&self, cx: &mut Context<Self>) -> Option<Div> {
        let mut ids = Vec::new();
        let (title, detail) = match &self.phase {
            Phase::Connecting => (
                format!("Connecting to {}…", self.target.name),
                self.target.address.clone(),
            ),
            Phase::AwaitingApproval { host_name, host_id } => {
                let id = self.env.identity.device_id().to_string();
                ids.push(("This device's ID".into(), id));
                ids.push((format!("{host_name}'s ID").into(), host_id.clone()));
                (
                    format!("Approve this device on {host_name}"),
                    "The request there must show this device's ID.".into(),
                )
            }
            Phase::Ended(reason) => (
                format!("Not connected to {}", self.target.name),
                reason.clone(),
            ),
            Phase::Reconnecting { .. } => return None,
            Phase::Live if self.picture.is_some() => return None,
            Phase::Live if self.env.decoder.is_none() => (
                format!("Connected to {}", self.target.name),
                "Video is not available in this build".into(),
            ),
            Phase::Live => (
                format!("Connected to {}", self.target.name),
                "Waiting for the first picture…".into(),
            ),
        };
        let ended = matches!(self.phase, Phase::Ended(_));
        let actions = div()
            .flex()
            .gap_2()
            .mt_4()
            .when(ended, |actions| {
                actions.child(
                    button("reconnect", "Reconnect", ButtonKind::Primary, true)
                        .on_click(cx.listener(|this, _, window, cx| this.reconnect(window, cx))),
                )
            })
            .child(
                button(
                    "leave",
                    if ended { "Close" } else { "Cancel" },
                    ButtonKind::Secondary,
                    true,
                )
                .on_click(|_, window, _| window.remove_window()),
            );
        let path = match self.phase {
            Phase::Ended(_) => Some(icons::UNPLUG),
            Phase::Live if self.env.decoder.is_none() => Some(icons::MONITOR),
            _ => None,
        };
        Some(
            ui::status(path, title, detail, ids)
                .absolute()
                .when(!self.is_live(), |status| status.child(actions)),
        )
    }

    /// Dims the last picture and keeps the pointer off it.
    fn reconnecting(&self, cx: &mut Context<Self>) -> Option<Div> {
        let Phase::Reconnecting { attempt, reason } = &self.phase else {
            return None;
        };
        let title = format!("Reconnecting to {}… (attempt {attempt})", self.target.name);
        let card = glass()
            .debug_selector(|| "reconnecting".into())
            .gap_4()
            .max_w(px(520.))
            .px_4()
            .py_3()
            .rounded_xl()
            .child(dot(theme::WARNING))
            .child(title_and_detail(title, reason.clone()))
            .child(
                button("cancel", "Cancel", ButtonKind::Secondary, true)
                    .debug_selector(|| "cancel".into())
                    // Closing the window disconnects.
                    .on_click(cx.listener(|_, _, window, _| window.remove_window())),
            );
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x00000080))
                .child(card),
        )
    }

    fn screen(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let view = cx.entity();
        let picture = self.picture.as_ref();
        let picture = picture.map(|picture| picture.surface.clone());
        let surface = canvas(
            {
                let view = view.clone();
                move |bounds, window, cx| {
                    let scale = window.scale_factor();
                    let rect = view.update(cx, |this, cx| {
                        this.set_screen_area(to_rect(bounds), scale, cx);
                        this.picture_rect()
                    });
                    rect.map(|rect| window.insert_hitbox(to_bounds(rect), HitboxBehavior::Normal))
                }
            },
            move |bounds, on_picture, window, cx| {
                let (focus, rect, cursor) = view.update(cx, |this, _| {
                    (
                        this.screen_focus.clone(),
                        this.picture_rect(),
                        this.cursor_style,
                    )
                });
                if let Some(on_picture) = on_picture {
                    window.set_cursor_style(cursor, &on_picture);
                }
                window.handle_input(&focus, ElementInputHandler::new(bounds, view.clone()), cx);
                if let (Some(picture), Some(rect)) = (picture, rect) {
                    picture.paint(to_bounds(rect), window);
                }
            },
        )
        .size_full();
        let mut screen = div()
            .id("screen")
            .track_focus(&self.screen_focus)
            .size_full()
            .bg(rgb(0x000000))
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_modifiers_changed(cx.listener(Self::modifiers_changed))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_scroll(cx.listener(Self::scroll))
            // Onto the toolbar or the drawer, which need the cursor. Typing is no reason to show it.
            .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
            .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                if !hovered {
                    this.leave_picture();
                }
            }));
        for (button, _) in BUTTONS {
            screen = screen
                .on_mouse_down(button, cx.listener(Self::mouse_down))
                .on_mouse_up(button, cx.listener(Self::mouse_up))
                .on_mouse_up_out(button, cx.listener(Self::mouse_up));
        }
        screen.child(surface).when(self.takes_files(), |screen| {
            screen
                // Asks the host for its folders while the user still aims.
                .on_drag_move(
                    cx.listener(|this, _: &DragMoveEvent<ExternalPaths>, window, cx| {
                        this.drawer("Desktop", window, cx);
                    }),
                )
                .on_drop(cx.listener(|this, dropped, window, cx| {
                    let drawer = this.drawer("Desktop", window, cx);
                    drawer.update(cx, |drawer, cx| drawer.drop_files(dropped, cx));
                }))
                .child(self.drop_overlay(cx))
        })
    }

    /// Whether files dropped on the screen are uploaded to the host now.
    fn takes_files(&self) -> bool {
        self.is_live()
            && !self.hud.view_only
            && self.env.files.is_some()
            && self.file_session.is_some()
    }

    /// Shows only while files are dragged over the screen, all of which it covers.
    fn drop_overlay(&self, cx: &gpui::App) -> Div {
        let hint = self.files.as_ref().map(|files| files.read(cx).drop_hint());
        div()
            .absolute()
            .inset_0()
            .p_2()
            .pr(px(8. + self.drawer_width()))
            .invisible()
            .drag_over::<ExternalPaths>(|style, _, _, _| style.visible())
            .child(
                div()
                    .debug_selector(|| "drop-overlay".into())
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .border_2()
                    .border_color(rgb(theme::ACCENT))
                    .bg(gpui::Hsla::from(rgb(theme::ACCENT)).opacity(0.15))
                    .child(notice(
                        hint.unwrap_or_else(|| "Drop to upload".into()),
                        theme::ACCENT,
                    )),
            )
    }

    /// What is known about the stream so far.
    fn stream_details(&self) -> String {
        let mut parts = Vec::new();
        if let Some(stats) = self.hud.stats {
            parts.push(format!("{:.0} fps", stats.fps));
            parts.push(format!("{:.1} Mbps", stats.bitrate_kbps as f32 / 1000.0));
            parts.push(codec_label(stats.codec).into());
        }
        parts.push(transport_label(self.hud.active_transport).into());
        if let Some(picture) = &self.picture {
            let (width, height) = picture.surface.size();
            parts.push(format!("{width}×{height}"));
        }
        // Zero until the host has encoded a picture.
        if let Some(stats) = self.hud.stats.filter(|stats| stats.encode_ms > 0.) {
            parts.push(format!("Enc {:.1} ms", stats.encode_ms));
        }
        match self.hud.rtt_ms {
            Some(rtt) if rtt >= 0.5 => parts.push(format!("RTT {rtt:.0} ms")),
            Some(_) => parts.push("RTT <1 ms".into()),
            None => {}
        }
        parts.join(" · ")
    }

    /// Without `occlude`, an ID or listeners, so that the pointer reaches the picture below.
    fn stats_hud(&self) -> Div {
        glass_look()
            .debug_selector(|| "stats-hud".into())
            .flex_none()
            .self_end()
            .max_w_full()
            .h(px(STATS_HEIGHT))
            .px_3()
            .rounded(px(STATS_HEIGHT / 2.))
            .text_size(px(12.))
            // Digits of one width, so that changing numbers do not shake the bar.
            .font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])))
            .text_color(rgb(theme::MUTED))
            .child(div().min_w_0().truncate().child(self.stream_details()))
    }

    fn desktop_badge(&self, vertical: bool) -> Option<AnyElement> {
        let text = self.hud.secure_desktop()?;
        let badge = if vertical {
            // The text is wider than the bar.
            let shield = div()
                .id("desktop-badge")
                .flex()
                .flex_none()
                .justify_center()
                .child(icon(icons::SHIELD_ALERT, 16., theme::WARNING));
            with_tooltip(shield, text)
        } else {
            badge(text)
                .id("desktop-badge")
                .bg(rgb(theme::WARNING))
                .text_color(rgb(theme::BACKGROUND))
                .font_weight(FontWeight::SEMIBOLD)
        };
        Some(
            badge
                .debug_selector(|| "desktop-badge".into())
                .into_any_element(),
        )
    }

    /// Says why clicks do nothing.
    fn view_only_badge(&self, vertical: bool) -> Option<AnyElement> {
        const TEXT: &str = "View only";
        let badge = if vertical {
            // The text is wider than the bar.
            let eye = div()
                .id("view-only-badge")
                .flex()
                .flex_none()
                .justify_center()
                .child(icon(icons::EYE, 16., theme::ACCENT_BRIGHT));
            with_tooltip(eye, TEXT)
        } else {
            badge(TEXT).id("view-only-badge")
        };
        self.hud.view_only.then(|| {
            badge
                .debug_selector(|| "view-only-badge".into())
                .into_any_element()
        })
    }

    fn mic_badge(&self) -> Option<AnyElement> {
        self.mic.as_ref()?;
        let badge = div()
            .id("mic-badge")
            .debug_selector(|| "mic-badge".into())
            .flex()
            .flex_none()
            .justify_center()
            .child(icon(icons::MIC, 14., theme::ACCENT_BRIGHT));
        Some(with_tooltip(badge, "The host gets your microphone").into_any_element())
    }

    /// In game mode the pointer is locked, so nothing in the full bar could be clicked.
    fn collapsed(&self) -> bool {
        self.hud.collapsed || self.hud.game_mode
    }

    fn toolbar(&self, edge: ToolbarEdge, cx: &mut Context<Self>) -> AnyElement {
        if !self.collapsed() {
            self.full_bar(edge, cx).into_any_element()
        } else if self.hud.view_only
            || self.mic.is_some()
            || self.is_recording()
            || self.env.toolbar.read(cx).prefs().collapsed_items.any()
        {
            self.collapsed_bar(edge, cx).into_any_element()
        } else {
            self.handle_bar(edge, cx).into_any_element()
        }
    }

    /// Lets the toolbar be dragged by `element`.
    fn draggable(&self, element: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        let view = cx.entity();
        element.on_drag(ToolbarGrip, move |_, _, window, cx| {
            let pointer = window.mouse_position();
            view.update(cx, |this, cx| this.start_toolbar_drag(pointer, cx));
            // The toolbar itself follows the pointer.
            cx.new(|_| Empty)
        })
    }

    fn grip(&self, vertical: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let grip = div()
            .id("grip")
            .debug_selector(|| "grip".into())
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .map(|grip| {
                if vertical {
                    grip.w(px(24.)).h(px(16.))
                } else {
                    grip.w(px(16.)).h(px(24.))
                }
            })
            .rounded_sm()
            .cursor_grab()
            .hover(|style| style.bg(rgba(theme::GLASS_BORDER)))
            .child(icon(icons::GRIP, 14., theme::FAINT));
        self.draggable(with_tooltip(grip, "Drag to any border"), cx)
    }

    fn expand(&mut self, cx: &mut Context<Self>) {
        self.hud.collapsed = false;
        cx.notify();
    }

    /// All that is left of a collapsed toolbar without items.
    fn handle_bar(&self, edge: ToolbarEdge, cx: &mut Context<Self>) -> Stateful<Div> {
        let (width, height) = if edge.is_vertical() {
            (6., 44.)
        } else {
            (44., 6.)
        };
        let handle = div()
            .id("handle")
            .debug_selector(|| "handle".into())
            .group("handle")
            .occlude()
            .track_focus(&self.hud_focus)
            .role(Role::Button)
            .aria_label("Expand toolbar")
            .flex_none()
            // Easier to hit than what it shows.
            .p(px(5.))
            .rounded_full()
            .cursor_pointer()
            .focus_visible(|style| style.bg(rgb(theme::ACCENT)))
            .child(
                div()
                    .debug_selector(|| "handle-bar".into())
                    .w(px(width))
                    .h(px(height))
                    .rounded_full()
                    .border_1()
                    .border_color(rgba(0x00000066))
                    .bg(rgba(0xFFFFFF80))
                    .group_hover("handle", |style| style.bg(rgba(0xFFFFFFE6))),
            )
            .on_click(cx.listener(|this, _, _, cx| this.expand(cx)));
        self.draggable(with_tooltip(handle, "Expand toolbar"), cx)
    }

    fn collapsed_bar(&self, edge: ToolbarEdge, cx: &mut Context<Self>) -> Stateful<Div> {
        let vertical = edge.is_vertical();
        let items = self.env.toolbar.read(cx).prefs().collapsed_items;
        let small = |button: Stateful<Div>| button.h(px(20.)).min_w(px(20.)).px(px(1.));
        let monitors = items.monitors.then(|| self.monitor_buttons(true, cx));
        let status = items.capture_status.then(|| self.capture_status(vertical));
        glass()
            .id("collapsed")
            .debug_selector(|| "collapsed".into())
            .min_w_0()
            .min_h_0()
            .map(|bar| {
                if vertical {
                    bar.flex_col().w(px(40.)).py_1()
                } else {
                    bar.h(px(26.)).px_1()
                }
            })
            .gap_1()
            .rounded(px(13.))
            .text_size(px(11.))
            .text_color(rgb(theme::MUTED))
            .child(self.grip(vertical, cx))
            .children(monitors.into_iter().flatten())
            .children(self.view_only_badge(vertical))
            .children(self.mic_badge())
            .children(status.into_iter().flatten())
            .children(self.recording_pill(cx).map(small))
            .children(items.disconnect.then(|| small(self.disconnect_button())))
            .child(
                small(icon_button(
                    "expand",
                    chevrons(edge).1,
                    "Expand toolbar",
                    ButtonKind::Secondary,
                ))
                .track_focus(&self.hud_focus)
                .on_click(cx.listener(|this, _, _, cx| this.expand(cx))),
            )
    }

    /// What is locked or captured now, if anything.
    fn capture_status(&self, vertical: bool) -> Vec<AnyElement> {
        let mut status: Vec<_> = self.desktop_badge(vertical).into_iter().collect();
        let (path, name) = match self.hud.capture_mode() {
            CaptureMode::GameMode => (icons::GAMEPAD, "Game Mode"),
            CaptureMode::HotkeysOnly => (icons::KEYBOARD, "Capturing all OS hotkeys"),
            CaptureMode::Disabled => return status,
        };
        let capture = div()
            .id("capture-status")
            .debug_selector(|| "capture-status".into())
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .whitespace_nowrap()
            .child(icon(path, 14., theme::ACCENT_BRIGHT))
            // The locked pointer cannot reach the tooltip.
            .when(self.hud.game_mode, |capture| {
                if vertical {
                    let keys = ESCAPE_CHORD.split('+');
                    capture.flex_col().gap_0().text_size(px(10.)).children(keys)
                } else {
                    capture.child(format!("{ESCAPE_CHORD} to release"))
                }
            });
        let capture = with_tooltip(capture, format!("{name} ({ESCAPE_CHORD} to release)"));
        status.push(capture.into_any_element());
        status
    }

    fn full_bar(&self, edge: ToolbarEdge, cx: &mut Context<Self>) -> impl IntoElement {
        let vertical = edge.is_vertical();
        let labels = self.labels && !vertical;
        let groups = [
            self.host_button(labels, cx).into_iter().collect(),
            self.monitor_buttons(false, cx),
            self.tools_group(labels, cx),
            self.status_group(vertical, cx),
            self.window_group(edge, cx),
            vec![self.disconnect_button().into_any_element()],
        ];
        let shown = groups.into_iter().filter(|group| !group.is_empty());
        let items = shown.enumerate().flat_map(|(index, group)| {
            let divider = (index > 0).then(|| {
                let divider = div().flex_none().bg(rgba(theme::GLASS_BORDER));
                if vertical {
                    divider.w(px(18.)).h(px(1.)).my_1().self_center()
                } else {
                    divider.w(px(1.)).h(px(18.))
                }
                .debug_selector(move || format!("divider-{index}"))
                .into_any_element()
            });
            divider.into_iter().chain(group)
        });
        // A small window, or one with the file drawer open, has no room for all of them.
        let items = div()
            .id("toolbar-items")
            .flex()
            .gap_1()
            .map(|list| {
                if vertical {
                    list.flex_col()
                        .items_stretch()
                        .min_h_0()
                        .overflow_y_scroll()
                } else {
                    list.items_center().min_w_0().overflow_x_scroll()
                }
            })
            .children(items);
        glass()
            .id("toolbar")
            .debug_selector(|| "toolbar".into())
            .gap_1()
            .rounded_xl()
            .map(|bar| {
                if vertical {
                    bar.flex_col().min_h_0().px_1().py_1p5()
                } else {
                    bar.min_w_0().h(px(36.)).px_1p5()
                }
            })
            .child(self.grip(vertical, cx))
            .child(items)
            .with_animation(
                "expand-toolbar",
                Animation::new(Duration::from_millis(150)).with_easing(ease_out_quint()),
                |bar, progress| bar.opacity(progress),
            )
    }

    /// A button for each display, or one for the menu of them.
    fn monitor_buttons(&self, compact: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let streamed = self.hud.streamed_display();
        let displays = &self.hud.displays;
        // There is nothing to choose.
        if displays.len() < 2 {
            return Vec::new();
        }
        if displays.len() > MAX_MONITOR_PILLS {
            let number = displays
                .iter()
                .position(|display| streamed.is_some_and(|streamed| streamed.id == display.id))
                .map(|index| (index + 1).to_string());
            let name = streamed.map_or("Choose a display".into(), display_label);
            let kind = on_or_quiet(self.hud.open_menu == Some(ToolbarMenu::Displays));
            let menu = icon_button("displays", icons::MONITOR, name, kind)
                .when(compact, |button| button.h(px(20.)).px(px(2.)))
                .children(number)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_menu(ToolbarMenu::Displays, cx);
                }));
            return vec![self.opens(ToolbarMenu::Displays, menu, cx)];
        }
        let buttons = displays.iter().enumerate().map(|(index, display)| {
            let active = streamed.is_some_and(|streamed| streamed.id == display.id);
            let kind = if active {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            };
            let number = index + 1;
            let id = display.id.clone();
            let name = display_label(display);
            let (height, width, text) = if compact {
                (18., 20., 11.)
            } else {
                (26., 26., 13.)
            };
            let pill = button(("monitor", number), number.to_string(), kind, true)
                .debug_selector(|| format!("monitor-{number}"))
                .aria_label(name.clone())
                .h(px(height))
                .min_w(px(width))
                .px(px(5.))
                .text_size(px(text))
                .when(!active && !compact, |pill| {
                    pill.bg(rgba(0)).border_color(rgba(0))
                });
            with_tooltip(pill, name)
                .aria_selected(active)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_display(id.clone(), window, cx);
                }))
                .into_any_element()
        });
        let screens = (!compact).then(|| {
            let screens = div().flex().flex_none().justify_center();
            screens
                .child(icon(icons::MONITOR, 16., theme::MUTED))
                .into_any_element()
        });
        screens.into_iter().chain(buttons).collect()
    }

    /// Notes where `button` is, for the menu that it opens.
    fn opens(
        &self,
        menu: ToolbarMenu,
        button: Stateful<Div>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = cx.entity();
        div()
            .flex_none()
            .child(button)
            .on_children_prepainted(move |children, _, cx| {
                view.update(cx, |this, _| {
                    this.menu_buttons.insert(menu, children[0].center());
                });
            })
            .into_any_element()
    }

    /// `hint` tells what is in the menu.
    fn menu_button(
        &self,
        menu: ToolbarMenu,
        (id, path): (&'static str, &'static str),
        name: impl Into<SharedString>,
        hint: &'static str,
        label: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = name.into();
        let open = self.hud.open_menu.map(ToolbarMenu::opened_by) == Some(menu);
        let button = icon_button(id, path, format!("{name}: {hint}"), on_or_quiet(open))
            .aria_expanded(open)
            .when(label, |button| labelled(button, name))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_menu(menu, cx)));
        self.opens(menu, button, cx)
    }

    /// Whether the host has anything for its menu.
    fn controls_host(&self) -> bool {
        [
            Capabilities::PRIVACY_SCREEN,
            Capabilities::KEEP_AWAKE,
            Capabilities::HOST_ACTIONS,
            Capabilities::REMOTE_UNLOCK_SAS,
        ]
        .into_iter()
        .any(|capability| self.hud.capabilities.contains(capability))
    }

    fn host_button(&self, label: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let path = match self.host_os {
            Some(HostOs::MacOs) => icons::OS_APPLE,
            Some(HostOs::Windows) => icons::OS_WINDOWS,
            None => icons::OS_GENERIC,
        };
        self.controls_host().then(|| {
            self.menu_button(
                ToolbarMenu::Host,
                ("host-menu", path),
                self.target.name.clone(),
                "lock, restart and privacy",
                label,
                cx,
            )
        })
    }

    fn tools_group(&self, labels: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let volume = if self.muted.load(Relaxed) {
            icons::VOLUME_MUTED
        } else {
            icons::VOLUME
        };
        vec![
            self.menu_button(
                ToolbarMenu::View,
                ("view-menu", icons::SLIDERS),
                "View",
                "screenshots, picture and connection",
                labels,
                cx,
            ),
            self.menu_button(
                ToolbarMenu::Input,
                ("input-menu", icons::KEYBOARD),
                "Input",
                "keyboard, mouse and clipboard",
                labels,
                cx,
            ),
            self.menu_button(
                ToolbarMenu::Audio,
                ("audio-menu", volume),
                "Sound",
                "speakers and microphone",
                labels,
                cx,
            ),
            icon_toggle(
                "files",
                icons::FOLDER,
                "Files: browse, upload and download",
                self.hud.files_open,
            )
            .when(labels, |button| labelled(button, "Files"))
            .on_click(cx.listener(|this, _, window, cx| this.toggle_files(window, cx)))
            .into_any_element(),
        ]
    }

    /// What the user should know about while it lasts.
    fn status_group(&self, vertical: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut group = Vec::new();
        let unlocks = self
            .hud
            .capabilities
            .contains(Capabilities::REMOTE_UNLOCK_SAS);
        match self.hud.secure_desktop() {
            Some(state) if unlocks => group.push(
                icon_button(
                    "sas",
                    icons::SHIELD_ALERT,
                    format!("{state}: send Ctrl+Alt+Del"),
                    ButtonKind::Warning,
                )
                .when(!vertical, |button| button.child("Ctrl+Alt+Del"))
                .on_click(cx.listener(|this, _, window, cx| this.send_sas(window, cx)))
                .into_any_element(),
            ),
            _ => group.extend(self.desktop_badge(vertical)),
        }
        group.extend(self.view_only_badge(vertical));
        group.extend(self.mic_badge());
        group.extend(self.recording_pill(cx).map(IntoElement::into_any_element));
        group
    }

    fn recording_pill(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        self.is_recording().then(|| {
            let pill = div()
                .id("recording")
                .debug_selector(|| "recording".into())
                .role(Role::Button)
                .aria_label("Stop recording")
                .tab_index(0)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .h(px(20.))
                .px(px(6.))
                .rounded_full()
                .bg(rgba((theme::DANGER << 8) | 0x40))
                .hover(|style| style.bg(rgba((theme::DANGER << 8) | 0x80)))
                .focus_visible(|style| style.bg(rgba((theme::DANGER << 8) | 0x80)))
                .cursor_pointer()
                .text_size(px(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(0xFCA5A5))
                .child("REC")
                .on_click(cx.listener(|this, _, window, cx| this.toggle_recording(window, cx)));
            with_tooltip(pill, "Stop recording")
        })
    }

    fn window_group(&self, edge: ToolbarEdge, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (path, name) = if self.fullscreen {
            (icons::MINIMIZE, "Exit fullscreen (Ctrl+Alt+Shift+F)")
        } else {
            (icons::MAXIMIZE, "Fullscreen (Ctrl+Alt+Shift+F)")
        };
        vec![
            icon_button("fullscreen", path, name, ButtonKind::Secondary)
                .on_click(cx.listener(|this, _, window, cx| this.toggle_fullscreen(window, cx)))
                .into_any_element(),
            icon_button(
                "collapse",
                chevrons(edge).0,
                "Collapse toolbar",
                ButtonKind::Secondary,
            )
            .track_focus(&self.hud_focus)
            .on_click(cx.listener(|this, _, window, cx| {
                this.hud.collapsed = true;
                this.hud.open_menu = None;
                this.back_to_screen(window, cx);
                cx.notify();
            }))
            .into_any_element(),
        ]
    }

    fn disconnect_button(&self) -> Stateful<Div> {
        let name = format!("Disconnect from {}", self.target.name);
        icon_button("disconnect", icons::UNPLUG, name, ButtonKind::Danger)
            .on_click(|_, window, _| window.remove_window())
    }

    fn select_display(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.change_prefs(|prefs| prefs.display_id = Some(id.clone()));
        self.client.send(ClientCommand::SelectDisplay(id));
        self.hud.open_menu = None;
        self.back_to_screen(window, cx);
        cx.notify();
    }

    fn toggle_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.files_open = !self.hud.files_open;
        self.hud.open_menu = None;
        if !self.hud.files_open {
            // The drawer may have had the focus.
            self.back_to_screen(window, cx);
        }
        self.drawer("Home", window, cx);
        cx.notify();
    }

    /// The file drawer, which may be hidden. A new one opens the host's folder `start`.
    fn drawer(
        &mut self,
        start: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<FilesDrawer> {
        // Kept while hidden, so transfers go on.
        if let Some(files) = &self.files {
            return files.clone();
        }
        let env = self.env.clone();
        let bridge = env.files.as_deref().zip(self.file_session.clone());
        let files = cx.new(|cx| FilesDrawer::new(bridge, start, window, cx));
        // Its toasts are part of this view.
        cx.observe(&files, |_, _, cx| cx.notify()).detach();
        cx.subscribe_in(
            &files,
            window,
            |this, _, _: &files_drawer::Closed, window, cx| {
                this.toggle_files(window, cx);
            },
        )
        .detach();
        self.files = Some(files.clone());
        files
    }

    fn menu(&self, menu: ToolbarMenu, cx: &mut Context<Self>) -> Stateful<Div> {
        let items = match menu {
            ToolbarMenu::Displays => self.display_items(cx),
            ToolbarMenu::Host => self.host_items(cx),
            ToolbarMenu::View => self.view_items(cx),
            ToolbarMenu::Input => self.input_items(cx),
            ToolbarMenu::Audio => self.audio_items(cx),
            ToolbarMenu::ConfirmRestart => self.restart_items(cx),
        };
        glass()
            // Each scrolls on its own.
            .id(("menu", menu as usize))
            .debug_selector(|| "menu".into())
            .w(px(MENU_WIDTH))
            .flex_col()
            .items_stretch()
            .gap_0p5()
            .min_h_0()
            .overflow_y_scroll()
            .p_1p5()
            .rounded_xl()
            .text_size(px(13.))
            .children(items)
            .on_mouse_down_out(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                // The toolbar's buttons close it themselves, or the one that opened it would
                // open it again.
                if !this.toolbar_bounds.contains(&event.position) {
                    this.hud.open_menu = None;
                    cx.notify();
                }
            }))
    }

    fn display_items(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let streamed = self.hud.streamed_display().map(|display| &display.id);
        let displays = self.hud.displays.iter().enumerate();
        let items = displays.map(|(index, display)| {
            let id = display.id.clone();
            let label = format!("{}  {}", index + 1, display_label(display));
            let kind = if streamed == Some(&display.id) {
                ButtonKind::On
            } else {
                ButtonKind::Secondary
            };
            button(("display", index), label, kind, true)
                .justify_start()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_display(id.clone(), window, cx);
                }))
                .into_any_element()
        });
        items.collect()
    }

    fn view_items(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let has = |capability| self.hud.capabilities.contains(capability);
        let mut items = Vec::new();
        if self.picture.is_some() {
            items.push(self.capture_row(cx).into_any_element());
        }
        if has(Capabilities::STREAM_QUALITY) {
            items.push(self.quality_row(cx).into_any_element());
        }
        if has(Capabilities::TARGET_FPS) {
            items.push(self.frame_rate_row(cx).into_any_element());
        }
        if has(Capabilities::BITRATE_LIMIT) {
            items.push(self.bitrate_row(cx).into_any_element());
        }
        if has(Capabilities::AUTO_FOLLOW) {
            items.push(self.follow_row(cx).into_any_element());
        }
        if has(Capabilities::MATCH_RESOLUTION) {
            let on = self.matches_resolution();
            items.push(
                switch_item(
                    "match-resolution",
                    "Fit host display to this window",
                    "",
                    on,
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_match_resolution(cx)))
                .into_any_element(),
            );
        }
        if !items.is_empty() {
            items.push(divider());
        }
        items.push(self.codec_row(cx).into_any_element());
        items.push(self.transport_row(cx).into_any_element());
        items.push(
            switch_item("show-stats", "Statistics", "", self.shows_stats())
                .on_click(cx.listener(|this, _, _, cx| this.toggle_stats(cx)))
                .into_any_element(),
        );
        items.push(divider());
        let awake = self.hud.keep_client_awake;
        items.push(
            switch_item("keep-client-awake", "Keep this screen awake", "", awake)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_keep_client_awake(cx)))
                .into_any_element(),
        );
        items
    }

    fn input_items(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let hud = &self.hud;
        let has = |capability| hud.capabilities.contains(capability);
        let mut items = vec![
            switch_item(
                "view-only",
                "View only",
                "The host gets no keys, clicks or files",
                hud.view_only,
            )
            .on_click(cx.listener(|this, _, window, cx| this.toggle_view_only(window, cx)))
            .into_any_element(),
            divider(),
        ];
        if has(Capabilities::FULL_HOTKEY_CAPTURE) {
            let detail = format!("Such as Alt+Tab. {ESCAPE_CHORD} to release");
            let on = hud.capture_hotkeys;
            items.push(
                switch_item("hotkeys", "Send system shortcuts to host", detail, on)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_hotkeys(window, cx)))
                    .into_any_element(),
            );
        }
        let swap = self.keys.swap_ctrl_cmd;
        items.push(
            switch_item("swap-ctrl-cmd", "Swap Ctrl and Cmd/Win", "", swap)
                .on_click(cx.listener(|this, _, window, cx| this.toggle_swap_ctrl_cmd(window, cx)))
                .into_any_element(),
        );
        if has(Capabilities::CLIPBOARD) {
            items.push(
                switch_item("clipboard", "Share clipboard", "", self.clipboard_enabled())
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_clipboard(cx)))
                    .into_any_element(),
            );
        }
        let mut mouse = Vec::new();
        if has(Capabilities::GAME_MODE) && !hud.view_only {
            // The menu is gone by the time the user needs to know the keys.
            let detail = format!("Locks the pointer. {ESCAPE_CHORD} to exit");
            mouse.push(
                switch_item("game-mode", "Game mode", detail, hud.game_mode)
                    .on_click(cx.listener(|this, _, window, cx| this.start_game_mode(window, cx)))
                    .into_any_element(),
            );
        }
        if has(Capabilities::AUTO_GAME_MODE) {
            mouse.push(
                switch_item(
                    "auto-game-mode",
                    "Automatic game mode",
                    "On while a game on the host holds the mouse",
                    hud.auto_game_mode,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_auto_game_mode(window, cx);
                }))
                .into_any_element(),
            );
        }
        if has(Capabilities::HOST_CURSOR) {
            let on = hud.show_host_cursor;
            mouse.push(
                switch_item("host-cursor", "Show the host's own cursor", "", on)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_host_cursor(cx)))
                    .into_any_element(),
            );
        }
        if !mouse.is_empty() {
            items.push(divider());
            items.extend(mouse);
        }
        items
    }

    fn host_items(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let hud = &self.hud;
        let has = |capability| hud.capabilities.contains(capability);
        let mut items = Vec::new();
        if has(Capabilities::HOST_ACTIONS) {
            let (lock, tasks) = (HostAction::Lock, HostAction::TaskManager);
            let task_manager = if self.host_os == Some(HostOs::MacOs) {
                "Activity Monitor"
            } else {
                "Task Manager"
            };
            items.push(
                action_row("host-lock", icons::LOCK, "Lock")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.host_action(lock, window, cx);
                    }))
                    .into_any_element(),
            );
            items.push(
                action_row("host-tasks", icons::ACTIVITY, task_manager)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.host_action(tasks, window, cx);
                    }))
                    .into_any_element(),
            );
        }
        if has(Capabilities::REMOTE_UNLOCK_SAS) {
            items.push(
                action_row("menu-sas", icons::SHIELD_ALERT, "Send Ctrl+Alt+Del")
                    .on_click(cx.listener(|this, _, window, cx| this.send_sas(window, cx)))
                    .into_any_element(),
            );
        }
        if has(Capabilities::HOST_ACTIONS) {
            items.push(
                action_row("host-restart", icons::RESTART, "Restart…")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_menu(ToolbarMenu::ConfirmRestart, cx);
                    }))
                    .into_any_element(),
            );
        }
        let mut switches = Vec::new();
        if has(Capabilities::PRIVACY_SCREEN) {
            switches.push(
                switch_item(
                    "privacy-screen",
                    "Privacy screen",
                    "Blacks out the host and blocks its mouse and keyboard",
                    hud.privacy_screen,
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_privacy_screen(cx)))
                .into_any_element(),
            );
        }
        if has(Capabilities::KEEP_AWAKE) {
            let on = hud.keep_host_awake;
            switches.push(
                switch_item("keep-host-awake", "Keep host awake", "", on)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_keep_host_awake(cx)))
                    .into_any_element(),
            );
        }
        if !items.is_empty() && !switches.is_empty() {
            items.push(divider());
        }
        items.extend(switches);
        items
    }

    fn capture_row(&self, cx: &mut Context<Self>) -> Div {
        let (color, record) = if self.is_recording() {
            (theme::DANGER, "Stop recording")
        } else {
            (theme::TEXT, "Record")
        };
        let screenshot = tile("screenshot", icons::CAMERA, theme::TEXT, "Screenshot")
            .on_click(cx.listener(|this, _, window, cx| this.take_screenshot(window, cx)));
        let record = tile("record", icons::RECORD, color, record)
            .on_click(cx.listener(|this, _, window, cx| this.toggle_recording(window, cx)));
        let row = div().flex().flex_none().gap_1p5().mb_1();
        row.child(screenshot).child(record)
    }

    fn follow_row(&self, cx: &mut Context<Self>) -> Div {
        let modes = [
            FollowMode::Off,
            FollowMode::Cursor,
            FollowMode::ActiveWindow,
            FollowMode::Both,
        ];
        let name = "Auto-follow";
        let choices = modes.map(|mode| {
            let on = self.hud.follow_mode == mode;
            choice("follow", name, follow_mode_label(mode), on)
                .on_click(cx.listener(move |this, _, _, cx| this.set_follow_mode(mode, cx)))
        });
        choice_row(name, choices)
    }

    fn codec_row(&self, cx: &mut Context<Self>) -> Div {
        let hevc = self.hud.capabilities.contains(Capabilities::HEVC);
        let prefs = [
            VideoCodecPref::Auto,
            VideoCodecPref::H264,
            VideoCodecPref::Hevc,
        ];
        let name = "Video codec";
        let choices = prefs.map(|pref| {
            let choice = choice("codec", name, pref.label(), self.hud.video_codec == pref);
            if hevc || pref != VideoCodecPref::Hevc {
                choice.on_click(cx.listener(move |this, _, _, cx| this.set_video_codec(pref, cx)))
            } else {
                unavailable(choice, "Needs HEVC hardware on both computers")
            }
        });
        choice_row(name, choices)
    }

    fn transport_row(&self, cx: &mut Context<Self>) -> Div {
        let quic = self.hud.capabilities.contains(Capabilities::QUIC_MEDIA);
        let prefs = [
            MediaTransportPref::Auto,
            MediaTransportPref::Quic,
            MediaTransportPref::Tcp,
        ];
        let name = "Transport";
        let choices = prefs.map(|pref| {
            let on = self.hud.media_transport == pref;
            let choice = choice("transport", name, pref.label(), on);
            if quic || pref != MediaTransportPref::Quic {
                choice
                    .on_click(cx.listener(move |this, _, _, cx| this.set_media_transport(pref, cx)))
            } else {
                unavailable(choice, "The host doesn't offer QUIC")
            }
        });
        choice_row(name, choices)
    }

    fn quality_row(&self, cx: &mut Context<Self>) -> Div {
        let qualities = [
            StreamQuality::Balanced,
            StreamQuality::Sharp,
            StreamQuality::Native,
        ];
        let name = "Sharpness";
        let choices = qualities.map(|quality| {
            let on = self.hud.stream_quality == quality;
            choice("quality", name, quality_label(quality), on)
                .on_click(cx.listener(move |this, _, _, cx| this.set_stream_quality(quality, cx)))
        });
        choice_row(name, choices)
    }

    fn frame_rate_row(&self, cx: &mut Context<Self>) -> Div {
        let name = "Frame rate";
        let choices = TARGET_FPS.map(|fps| {
            let label = match fps {
                AUTO_FPS => "Auto".into(),
                fps => fps.to_string(),
            };
            choice("fps", name, label, self.target_fps() == fps)
                .on_click(cx.listener(move |this, _, _, cx| this.set_target_fps(fps, cx)))
        });
        choice_row(name, choices)
    }

    fn bitrate_row(&self, cx: &mut Context<Self>) -> Div {
        let name = "Most Mbit/s";
        let limit = self
            .prefs
            .as_ref()
            .map_or(AUTO_BITRATE, |p| p.bitrate_limit);
        let choices = BITRATE_LIMITS.map(|mbps| {
            let label = match mbps {
                AUTO_BITRATE => "Auto".into(),
                mbps => mbps.to_string(),
            };
            choice("bitrate", name, label, limit == mbps)
                .on_click(cx.listener(move |this, _, _, cx| this.set_bitrate_limit(mbps, cx)))
        });
        choice_row(name, choices)
    }

    fn restart_items(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let cancel = small_button("cancel-restart", "Cancel", ButtonKind::Secondary).on_click(
            cx.listener(|this, _, _, cx| this.toggle_menu(ToolbarMenu::ConfirmRestart, cx)),
        );
        let restart = small_button("confirm-restart", "Restart", ButtonKind::Danger).on_click(
            cx.listener(|this, _, window, cx| this.host_action(HostAction::Restart, window, cx)),
        );
        let buttons = div().flex().justify_end().gap_1p5();
        let question = div()
            .flex()
            .flex_none()
            .flex_col()
            .gap_3()
            .p_2()
            .child(format!("Restart {}?", self.target.name))
            .child(buttons.child(cancel).child(restart));
        vec![question.into_any_element()]
    }

    fn audio_items(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let has = |capability| self.hud.capabilities.contains(capability);
        let audible = !self.muted.load(Relaxed);
        let mut items = vec![switch_item("mute", "Play on this device", "", audible)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_mute(cx)))
            .into_any_element()];
        if has(Capabilities::HOST_AUDIO_MUTE) {
            let audible = !self.hud.host_audio_muted;
            items.push(
                switch_item("host-mute", "Play on the host", "", audible)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_host_mute(cx)))
                    .into_any_element(),
            );
        }
        if has(Capabilities::MIC) {
            let (name, on) = ("Send microphone to host", self.mic.is_some());
            let row = if has(Capabilities::MIC_VIRTUAL_DEVICE) {
                switch_item("mic", name, "", on)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_mic(cx)))
            } else {
                switch_item("mic", name, mic_needs(self.host_os), on)
                    .text_color(rgb(theme::MUTED))
                    .cursor_default()
            };
            items.push(divider());
            items.push(row.into_any_element());
        }
        items
    }

    fn overlay(&self, cx: &mut Context<Self>) -> Div {
        let (edge, position) = self.dock(cx);
        let inset = |side| {
            px(match (side == edge, self.collapsed()) {
                (false, _) => TOOLBAR_MARGIN,
                (true, false) => 10.,
                (true, true) => 4.,
            })
        };
        // The open drawer would cover the button that closes it.
        let drawer = px(self.drawer_width());
        let view = cx.entity();
        let toolbar = lane(edge, position, self.toolbar(edge, cx)).on_children_prepainted(
            move |children, _, cx| {
                view.update(cx, |this, _| this.toolbar_bounds = children[1]);
            },
        );
        // Side by side, starting at the border of the toolbar.
        let from_edge = |place: Div| match edge {
            ToolbarEdge::Top => place.flex().flex_col(),
            ToolbarEdge::Bottom => place.flex().flex_col_reverse(),
            ToolbarEdge::Left => place.flex().flex_row(),
            ToolbarEdge::Right => place.flex().flex_row_reverse(),
        };
        // A reconnect can take away what the host's menu had.
        let has_items =
            |menu: &ToolbarMenu| menu.opened_by() != ToolbarMenu::Host || self.controls_host();
        let menu = self.hud.open_menu.filter(has_items);
        // Scrolls where the window is too low for it.
        let menu = menu.map(|menu| {
            let beside = self.menu_position(menu, edge).unwrap_or(position);
            // The same animation for all menus, so that it does not repeat from one to the next.
            let menu = self.menu(menu, cx).with_animation(
                "open-menu",
                Animation::new(Duration::from_millis(120)).with_easing(ease_out_quint()),
                |menu, progress| menu.opacity(progress),
            );
            let menu = lane(edge, beside, menu.into_any_element());
            from_edge(div().absolute().inset_0()).child(menu.flex_shrink(1.).min_h_0())
        });
        from_edge(div())
            .absolute()
            .top(inset(ToolbarEdge::Top))
            .bottom(inset(ToolbarEdge::Bottom))
            .left(inset(ToolbarEdge::Left))
            .right(inset(ToolbarEdge::Right) + drawer)
            .gap_2()
            .child(toolbar)
            // The room that the toolbar leaves. In layers, so that a menu moves nothing and hides no
            // message.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .relative()
                    .children(self.shows_stats().then(|| {
                        let corner = div().absolute().inset_0().flex().flex_col().justify_end();
                        corner.child(self.stats_hud())
                    }))
                    .children(menu)
                    .child(self.messages(edge, cx)),
            )
    }

    fn toast_notice(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let toast = self.toast.as_ref()?;
        let notice = notice(toast.text.clone(), theme::BORDER)
            .id("toast")
            .debug_selector(|| "toast".into())
            .max_w_full()
            .py_2();
        // Clicks on others reach the host.
        Some(match toast.file.clone() {
            Some(file) => notice
                .occlude()
                .cursor_pointer()
                .hover(|toast| toast.border_color(rgb(theme::ACCENT)))
                .role(Role::Button)
                .aria_label(format!("{}. Show in folder", toast.text))
                .on_click(cx.listener(move |this, _, _, _| (this.reveal)(&file))),
            None => notice,
        })
    }

    fn messages(&self, edge: ToolbarEdge, cx: &mut Context<Self>) -> Div {
        div()
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .when(edge == ToolbarEdge::Bottom, |messages| {
                // Above the statistics.
                let stats = px(STATS_HEIGHT + 8.);
                messages
                    .justify_end()
                    .when(self.shows_stats(), |messages| messages.pb(stats))
            })
            .items_center()
            .gap_2()
            .children(self.toast_notice(cx))
            .children(self.capture_failure.clone().map(|failure| {
                let dismiss = cx.listener(|this, _, _, cx| {
                    this.capture_failure = None;
                    cx.notify();
                });
                let text = format!("Input capture stopped: {}", failure.message);
                banner("dismiss-capture", text, theme::DANGER, dismiss).when(
                    failure.needs_permission,
                    |banner| {
                        let label = "Allow in System Settings";
                        banner.child(
                            button("allow-capture", label, ButtonKind::Primary, true)
                                .on_click(|_, _, _| request_capture_permission()),
                        )
                    },
                )
            }))
            .children(self.notice.clone().map(|text| {
                let dismiss = cx.listener(|this, _, _, cx| {
                    this.notice = None;
                    cx.notify();
                });
                banner("dismiss", text, theme::DANGER, dismiss)
            }))
            .children(
                self.files
                    .as_ref()
                    .and_then(|files| files.update(cx, |files, cx| files.toast(cx))),
            )
    }
}

impl Render for SessionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.is_live();
        let reconnecting = self.reconnecting(cx);
        self.fullscreen = window.is_fullscreen();
        let width = f32::from(window.viewport_size().width) - self.drawer_width();
        self.labels = width >= LABELS_WIDTH;
        // Windows does not say that the pointer left for the title bar.
        if !window.is_window_hovered() {
            self.leave_picture();
        }
        self.sync_cursor(window);
        div()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::shortcut))
            .on_drag_move(cx.listener(Self::drag_toolbar))
            // Together these hear of every release, also over the toolbar and outside the window.
            .capture_any_mouse_up(cx.listener(Self::drop_toolbar))
            .on_mouse_up_out(gpui::MouseButton::Left, cx.listener(Self::drop_toolbar))
            .on_key_down(navigate_focus)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(theme::BACKGROUND))
            .when(live || reconnecting.is_some(), |view| {
                view.child(self.screen(cx))
            })
            .children(self.status(cx))
            .children(reconnecting)
            .when(live, |view| view.child(self.overlay(cx)))
            // The end of the session also ends a recording.
            .when(!live, |view| {
                view.children(self.toast_notice(cx).map(|toast| {
                    let place = div().absolute().top(px(TOOLBAR_MARGIN)).w_full();
                    place.flex().justify_center().child(toast)
                }))
            })
            .when(live && self.hud.files_open, |view| {
                view.children(self.files.clone())
            })
    }
}

/// Lets the OS turn keys into text, so layouts, dead keys and IMEs work as they do locally.
impl EntityInputHandler for SessionView {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.composing.is_empty()).then(|| 0..self.composing.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.composing.clear();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.composing.clear();
        // Captured keys were already sent as physical keys.
        if !text.is_empty() && self.sends_window_keys() {
            self.send_input(InputEvent::TextInput { text: text.into() });
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.composing = text.into();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

fn new_guard(enabled: bool) -> SharedGuard {
    Arc::new(Mutex::new(ClipboardSyncGuard::new(enabled)))
}

fn connect(
    env: &SessionEnv,
    target: &SessionTarget,
    muted: &Arc<AtomicBool>,
    recording: &SharedRecording,
    window: &mut Window,
    cx: &mut Context<SessionView>,
) -> Connection {
    let (events, received) = mpsc::channel(EVENT_BUFFER);
    let (updates, mut pending_updates) = mpsc::unbounded_channel();
    let (pictures, mut latest) = watch::channel(None);
    let options = ConnectOptions {
        addresses: target.candidates.clone(),
        identity: env.identity.clone(),
        device_name: env.device_name.clone(),
        pinned_cert: target.pinned_cert,
        media_transport: env.store.load_host_prefs(&target.address).media_transport,
        camera_monitor: false,
    };
    let decoder = env.decoder.clone();
    let client = IrisClient::connect(&env.runtime, options, events);
    let capture_updates = updates.clone();
    let capture = SessionCaptureBridge::new(client.sender(), move |event| {
        let _ = capture_updates.send(Update::Capture(event));
    });
    // Weak, because a sender would keep the session open.
    let commands = client.sender().downgrade();
    let gamepads = SessionGamepads::new(commands.clone());
    let rumble = gamepads.rumbler();
    let muted = muted.clone();
    let outputs = Outputs {
        updates,
        pictures,
        recording: recording.clone(),
    };
    std::thread::spawn(move || {
        let mut sound = Sound::new(muted);
        let play = |packet: &[u8]| sound.play(packet);
        pump(received, decoder, play, rumble, commands, outputs);
    });
    Connection {
        client,
        capture,
        gamepads,
        updates: cx.spawn_in(window, async move |this, cx| {
            while let Some(update) = pending_updates.recv().await {
                let handled = this.update_in(cx, |this, window, cx| {
                    this.handle_update(update, window, cx);
                });
                if handled.is_err() {
                    return;
                }
            }
        }),
        pictures: cx.spawn_in(window, async move |this, cx| {
            while latest.changed().await.is_ok() {
                let Some(picture) = latest.borrow_and_update().clone() else {
                    continue;
                };
                let shown = this.update_in(cx, |this, window, cx| {
                    this.show_picture(picture, window, cx);
                });
                if shown.is_err() {
                    return;
                }
            }
        }),
    }
}

/// Where the decoding thread leaves what it does not play.
struct Outputs {
    updates: mpsc::UnboundedSender<Update>,
    pictures: watch::Sender<Option<VideoPicture>>,
    recording: SharedRecording,
}

/// Decodes and records video in order, plays sound and rumble, and passes everything else on. The UI gets only
/// the newest picture.
fn pump(
    mut events: mpsc::Receiver<ClientEvent>,
    factory: Option<DecoderFactory>,
    mut play: impl FnMut(&[u8]) -> Result<(), String>,
    rumble: impl Fn(Rumble),
    commands: mpsc::WeakUnboundedSender<ClientCommand>,
    outputs: Outputs,
) {
    let Outputs {
        updates,
        pictures,
        recording,
    } = outputs;
    let mut decoder = None;
    let mut last_error = None;
    let mut keyframe_wait = KEYFRAME_WAIT;
    let mut next_request = Instant::now();
    while let Some(event) = events.blocking_recv() {
        let frame = match event {
            ClientEvent::VideoFrame(frame) => frame,
            ClientEvent::AudioPacket(packet) => {
                if let Err(error) = play(&packet) {
                    let _ = updates.send(Update::MediaError(error));
                }
                continue;
            }
            ClientEvent::GamepadRumble(motors) => {
                rumble(motors);
                continue;
            }
            event => {
                if updates.send(Update::Client(event)).is_err() {
                    return;
                }
                continue;
            }
        };
        if let Some(saved) = record(&recording, &frame) {
            let _ = updates.send(Update::Recorded(saved));
        }
        let Some(factory) = &factory else { continue };
        let decoded = decode(&mut decoder, factory, frame);
        match decoded {
            Ok(Some(picture)) => {
                last_error = None;
                keyframe_wait = KEYFRAME_WAIT;
                pictures.send_replace(Some(picture));
            }
            Ok(None) => {}
            Err(VideoError::NeedsKeyframe) => {
                if Instant::now() < next_request {
                    continue;
                }
                if let Some(commands) = commands.upgrade() {
                    let _ = commands.send(ClientCommand::RequestKeyframe);
                }
                next_request = Instant::now() + keyframe_wait;
                keyframe_wait = (keyframe_wait * 2).min(MAX_KEYFRAME_WAIT);
            }
            // A broken stream fails on every frame; say it once.
            Err(VideoError::Failed(error)) if last_error.as_ref() == Some(&error) => {}
            Err(VideoError::Failed(error)) => {
                let _ = updates.send(Update::MediaError(error.clone()));
                last_error = Some(error);
            }
        }
    }
}

/// Returns what there is to say about it. An error ends the recording, and keeps what it has.
fn record(recording: &SharedRecording, frame: &BinaryFrame) -> Option<Result<PathBuf, String>> {
    let mut recording = recorder::lock(recording);
    match recording.as_mut()?.push(frame) {
        Ok(ended) => ended.map(Ok),
        Err(error) => {
            let kept = recording.take().and_then(Recording::finish);
            Some(Err(match kept {
                Some(Ok(path)) => format!("{error}. What came before is in {}", file_name(&path)),
                _ => error.to_string(),
            }))
        }
    }
}

fn file_name(path: &Path) -> Cow<'_, str> {
    path.file_name().unwrap_or_default().to_string_lossy()
}

fn decode(
    decoder: &mut Option<Box<dyn FrameReceiver>>,
    factory: &DecoderFactory,
    frame: BinaryFrame,
) -> Result<Option<VideoPicture>, VideoError> {
    let decoder = match decoder {
        Some(decoder) => decoder,
        None => decoder.insert(factory().map_err(VideoError::Failed)?),
    };
    decoder.receive_surface(frame)
}

fn request_capture_permission() {
    #[cfg(target_os = "macos")]
    iris_input_capture::request_accessibility_permission();
}

/// Only for the mouse event being handled.
fn remote_button(button: gpui::MouseButton) -> Option<MouseButton> {
    // GPUI turns Ctrl+click into a right click on macOS, but what it means is up to the host.
    #[cfg(target_os = "macos")]
    if left_button_event() {
        return Some(MouseButton::Left);
    }
    let mut buttons = BUTTONS.into_iter();
    buttons
        .find(|(local, _)| *local == button)
        .map(|(_, remote)| remote)
}

/// Whether AppKit is delivering a press or release of the left button.
#[cfg(target_os = "macos")]
fn left_button_event() -> bool {
    use objc2_app_kit::{NSApplication, NSEventType};

    objc2::MainThreadMarker::new()
        .and_then(|main_thread| NSApplication::sharedApplication(main_thread).currentEvent())
        .is_some_and(|event| {
            matches!(
                event.r#type(),
                NSEventType::LeftMouseDown | NSEventType::LeftMouseUp
            )
        })
}

/// GPUI's horizontal axis is positive to the left, the protocol's to the right.
fn scroll_notches(delta: ScrollDelta, shift: bool) -> (f32, f32) {
    let (x, y) = match delta {
        ScrollDelta::Lines(lines) => (lines.x / LINES_PER_NOTCH, lines.y / LINES_PER_NOTCH),
        ScrollDelta::Pixels(pixels) => (
            f32::from(pixels.x) / PIXELS_PER_NOTCH,
            f32::from(pixels.y) / PIXELS_PER_NOTCH,
        ),
    };
    if cfg!(windows) && shift {
        // GPUI already turned Shift+wheel sideways; the host does that itself.
        return (0.0, x);
    }
    (-x, y)
}

fn glass() -> Div {
    glass_look().occlude()
}

fn glass_look() -> Div {
    div()
        .flex()
        .items_center()
        .border_1()
        .border_color(rgba(theme::GLASS_BORDER))
        .bg(rgba(theme::GLASS))
        .shadow_md()
}

/// Puts `child` at `position` along the border. At 0.0 and 1.0 it touches the ends.
fn lane(edge: ToolbarEdge, position: f32, child: AnyElement) -> Div {
    let space = |share| div().flex_grow(share).flex_shrink(0.).flex_basis(px(0.));
    div()
        .flex()
        .flex_none()
        .map(|lane| {
            if edge.is_vertical() {
                lane.flex_col().h_full()
            } else {
                lane.w_full()
            }
        })
        .child(space(position))
        .child(child)
        .child(space(1. - position))
}

/// The icons that collapse the toolbar towards its border and expand it again.
fn chevrons(edge: ToolbarEdge) -> (&'static str, &'static str) {
    match edge {
        ToolbarEdge::Top => (icons::CHEVRON_UP, icons::CHEVRON_DOWN),
        ToolbarEdge::Bottom => (icons::CHEVRON_DOWN, icons::CHEVRON_UP),
        ToolbarEdge::Left => (icons::CHEVRON_LEFT, icons::CHEVRON_RIGHT),
        ToolbarEdge::Right => (icons::CHEVRON_RIGHT, icons::CHEVRON_LEFT),
    }
}

/// Keeps this device's cursor invisible until dropped. GPUI has no cursor style for that.
struct HiddenCursor(());

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn ShowCursor(show: i32) -> i32;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
}

impl HiddenCursor {
    fn new() -> Self {
        // SAFETY: no preconditions. The OS counts these calls; `drop` makes the matching one.
        #[cfg(windows)]
        unsafe {
            ShowCursor(0)
        };
        #[cfg(target_os = "macos")]
        unsafe {
            CGDisplayHideCursor(CGMainDisplayID())
        };
        Self(())
    }
}

impl Drop for HiddenCursor {
    fn drop(&mut self) {
        // SAFETY: no preconditions.
        #[cfg(windows)]
        unsafe {
            ShowCursor(1)
        };
        #[cfg(target_os = "macos")]
        unsafe {
            CGDisplayShowCursor(CGMainDisplayID())
        };
    }
}

fn menu_row(id: &'static str, name: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(|| id.into())
        .aria_label(name)
        .tab_index(0)
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .min_h(px(34.))
        .px_2()
        .rounded_md()
        .cursor_pointer()
        .hover(|style| style.bg(rgba(theme::GLASS_BORDER)))
        .focus_visible(|style| style.bg(rgba(theme::GLASS_BORDER)))
}

fn action_row(id: &'static str, path: &'static str, name: &'static str) -> Stateful<Div> {
    menu_row(id, name)
        .role(Role::Button)
        .child(icon(path, 16., theme::MUTED))
        .child(name)
}

/// An action that stands out from the rows below it.
fn tile(id: &'static str, path: &'static str, color: u32, name: &'static str) -> Stateful<Div> {
    menu_row(id, name)
        .role(Role::Button)
        .flex_1()
        .justify_center()
        .bg(rgba(0xFFFFFF0D))
        .child(icon(path, 16., color))
        .child(name)
}

fn divider() -> AnyElement {
    let line = div().flex_none().h(px(1.)).mx_2().my_1();
    line.bg(rgba(theme::GLASS_BORDER)).into_any_element()
}

/// Adds a name beside the icon of a toolbar button.
fn labelled(button: Stateful<Div>, name: impl Into<SharedString>) -> Stateful<Div> {
    let name = div().max_w(px(120.)).truncate().child(name.into());
    button.px_2().gap_1p5().child(name)
}

/// One of the choices in a [`choice_row`]. `name` is that of the row.
fn choice(
    group: &'static str,
    name: &'static str,
    label: impl Into<SharedString>,
    on: bool,
) -> Stateful<Div> {
    let label = label.into();
    segment(format!("{group}-{label}"), label.clone(), None, on)
        .role(Role::RadioButton)
        .aria_label(format!("{name}: {label}"))
        .aria_toggled(toggled(on))
        .flex_1()
        .justify_center()
        .h(px(24.))
        .px_0()
        .text_size(px(12.))
        .map(|choice| {
            let color = if on {
                rgb(theme::BORDER_STRONG)
            } else {
                rgba(0)
            };
            choice.bg(color).border_color(color)
        })
}

/// A choice without a click handler, and why it has none.
fn unavailable(choice: Stateful<Div>, why: &'static str) -> Stateful<Div> {
    with_tooltip(choice.opacity(0.45).cursor_default(), why)
}

/// The choices of all rows are equally wide together, so that they line up.
fn choice_row(name: &'static str, choices: impl IntoIterator<Item = Stateful<Div>>) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .h(px(36.))
        .pl_2()
        .child(name)
        .child(
            segments()
                .w(px(236.))
                .gap_0()
                .p(px(2.))
                .bg(rgb(theme::BACKGROUND))
                .children(choices),
        )
}

fn small_button(id: &'static str, label: &'static str, kind: ButtonKind) -> Stateful<Div> {
    button(id, label, kind, true)
        .debug_selector(|| id.into())
        .h(px(28.))
}

/// `detail` is a quieter line below the name, or empty.
fn switch_item(
    id: &'static str,
    name: &'static str,
    detail: impl Into<SharedString>,
    on: bool,
) -> Stateful<Div> {
    let detail = detail.into();
    let text = div().flex_1().min_w_0().child(name);
    let row = menu_row(id, name)
        .role(Role::Switch)
        .aria_toggled(toggled(on));
    if detail.is_empty() {
        return row.child(text).child(switch(on));
    }
    row.py(px(5.))
        .aria_label(format!("{name}. {detail}"))
        .child(text.child(muted(detail).text_size(px(11.))))
        .child(switch(on))
}

/// Why the microphone is disabled for a host without a virtual audio cable.
fn mic_needs(host: Option<HostOs>) -> String {
    let cable = match host {
        Some(HostOs::Windows) => "VB-CABLE",
        Some(HostOs::MacOs) => "BlackHole",
        None => "VB-CABLE (Windows) or BlackHole (macOS)",
    };
    format!("Microphone passthrough requires {cable} on the host")
}

fn toggled(on: bool) -> Toggled {
    if on {
        Toggled::True
    } else {
        Toggled::False
    }
}

fn on_or_quiet(on: bool) -> ButtonKind {
    if on {
        ButtonKind::On
    } else {
        ButtonKind::Secondary
    }
}

fn icon_toggle(
    id: &'static str,
    path: &'static str,
    name: impl Into<SharedString>,
    on: bool,
) -> Stateful<Div> {
    icon_button(id, path, name, on_or_quiet(on)).aria_toggled(toggled(on))
}

fn to_rect(bounds: Bounds<Pixels>) -> Rect {
    Rect {
        x: bounds.origin.x.into(),
        y: bounds.origin.y.into(),
        width: bounds.size.width.into(),
        height: bounds.size.height.into(),
    }
}

fn to_bounds(rect: Rect) -> Bounds<Pixels> {
    Bounds {
        origin: gpui::point(px(rect.x), px(rect.y)),
        size: gpui::size(px(rect.width), px(rect.height)),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use gpui::{point, FileDropEvent, Modifiers, TestAppContext, VisualTestContext};
    use iris_input_capture::{CaptureError, WindowHandle};
    use iris_proto::protocol::{CursorShape, DesktopState, DisplayInfo, InputMode, StandardCursor};

    use super::*;
    use crate::capture_bridge::Capture;
    use crate::integration::{DecodedFrame, FileRequests};
    use crate::state::{SavedDevice, StreamStats};
    use crate::toolbar_prefs::CollapsedItems;
    use crate::video_surface::VideoFrameSurface;
    use crate::views::files_drawer::{FileTransferEvent, FileTransferRequest, Listing, Shortcut};

    struct FakeDecoder;

    impl FrameReceiver for FakeDecoder {
        fn receive(&mut self, frame: BinaryFrame) -> Result<Option<DecodedFrame>, VideoError> {
            let BinaryFrame::Video {
                keyframe,
                display_gen,
                data,
                ..
            } = frame
            else {
                panic!("not video")
            };
            if !keyframe {
                return Err(VideoError::NeedsKeyframe);
            }
            Ok(Some(DecodedFrame {
                width: 1,
                height: 1,
                display_gen,
                bgra: data.to_vec(),
            }))
        }
    }

    fn video(keyframe: bool, display_gen: u32, data: &'static [u8]) -> ClientEvent {
        ClientEvent::VideoFrame(BinaryFrame::Video {
            keyframe,
            codec: VideoCodec::H264,
            timestamp_us: 0,
            display_gen,
            data: bytes::Bytes::from_static(data),
        })
    }

    #[test]
    fn pump_keeps_the_newest_picture_and_reports_problems_once() {
        let (events, received) = mpsc::channel(16);
        let (updates, mut seen) = mpsc::unbounded_channel();
        let (pictures, latest) = watch::channel(None);
        for event in [
            video(true, 1, &[1, 2, 3, 4]),
            video(true, 2, &[5, 6, 7, 8]),
            video(false, 2, &[]),
            video(false, 2, &[]),
            video(true, 3, &[0]),
            video(true, 3, &[0]),
            ClientEvent::AudioPacket(bytes::Bytes::from_static(&[1])),
            ClientEvent::DesktopStateChanged(DesktopState::LockScreen),
            ClientEvent::AudioPacket(bytes::Bytes::from_static(&[2])),
        ] {
            events.try_send(event).unwrap();
        }
        drop(events);
        let (client, mut commands) = IrisClient::for_test();
        let mut played = Vec::new();
        pump(
            received,
            Some(Arc::new(|| Ok(Box::new(FakeDecoder)))),
            |packet| {
                played.extend_from_slice(packet);
                Ok(())
            },
            |_| {},
            client.sender().downgrade(),
            Outputs {
                updates,
                pictures,
                recording: SharedRecording::default(),
            },
        );

        assert_eq!(played, [1, 2]);
        let picture = latest.borrow().clone().unwrap();
        assert_eq!(picture.display_gen, 2);
        assert!(matches!(
            picture.surface,
            VideoFrameSurface::Image(image) if image.as_bytes(0) == Some(&[5, 6, 7, 8][..])
        ));
        let mut errors = 0;
        let mut states = 0;
        while let Ok(update) = seen.try_recv() {
            match update {
                Update::MediaError(_) => errors += 1,
                Update::Client(ClientEvent::DesktopStateChanged(_)) => states += 1,
                _ => panic!("unexpected update"),
            }
        }
        // The picture of the wrong size.
        assert_eq!((errors, states), (1, 1));
        assert_eq!(commands.try_recv(), Ok(ClientCommand::RequestKeyframe));
        assert!(commands.try_recv().is_err());
    }

    fn sent(commands: &mut mpsc::UnboundedReceiver<ClientCommand>) -> Vec<InputEvent> {
        std::iter::from_fn(|| commands.try_recv().ok())
            .filter_map(|command| match command {
                ClientCommand::SendInput(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    fn sym(keysym: u32, down: bool) -> InputEvent {
        InputEvent::KeySym { keysym, down }
    }

    #[derive(Debug, PartialEq)]
    enum CaptureCall {
        Attached(WindowHandle),
        Focused(bool),
        Mode(CaptureMode),
        Dropped,
    }

    /// Stands in for the OS hooks of a session.
    #[derive(Clone, Default)]
    struct FakeCapture {
        calls: Rc<RefCell<Vec<CaptureCall>>>,
        broken: Rc<Cell<bool>>,
    }

    impl FakeCapture {
        fn bridge(&self) -> SessionCaptureBridge {
            let fake = self.clone();
            SessionCaptureBridge::with_start(Box::new(move |window| {
                fake.calls.borrow_mut().push(CaptureCall::Attached(window));
                Ok(Box::new(StartedCapture(fake.clone())))
            }))
        }

        fn take(&self) -> Vec<CaptureCall> {
            self.calls.take()
        }
    }

    struct StartedCapture(FakeCapture);

    impl Capture for StartedCapture {
        fn set_mode(&self, mode: CaptureMode) -> Result<(), CaptureError> {
            self.0.calls.borrow_mut().push(CaptureCall::Mode(mode));
            if self.0.broken.get() {
                return Err(CaptureError::WorkerNotResponding);
            }
            Ok(())
        }

        fn set_focused(&self, focused: bool) -> Result<(), CaptureError> {
            let mut calls = self.0.calls.borrow_mut();
            calls.push(CaptureCall::Focused(focused));
            Ok(())
        }
    }

    impl Drop for StartedCapture {
        fn drop(&mut self) {
            self.0.calls.borrow_mut().push(CaptureCall::Dropped);
        }
    }

    fn live_view(
        files: Option<Box<dyn FileTransferBridge>>,
        cx: &mut TestAppContext,
    ) -> (
        Entity<SessionView>,
        mpsc::UnboundedReceiver<ClientCommand>,
        &mut VisualTestContext,
    ) {
        live_view_with(files, &FakeCapture::default(), cx)
    }

    /// A live view of 800x600 without a connection.
    fn live_view_with<'a>(
        files: Option<Box<dyn FileTransferBridge>>,
        capture: &FakeCapture,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<SessionView>,
        mpsc::UnboundedReceiver<ClientCommand>,
        &'a mut VisualTestContext,
    ) {
        // There is no such folder, so the preferences are the defaults.
        let folder = Path::new("no-such-folder");
        let toolbar = cx.new(|_| ToolbarPrefsStore::load(folder));
        live_view_at(folder, files, capture, toolbar, cx)
    }

    /// As [`live_view_with`], with the saved hosts in `folder`.
    fn live_view_at<'a>(
        folder: &Path,
        files: Option<Box<dyn FileTransferBridge>>,
        capture: &FakeCapture,
        toolbar: Entity<ToolbarPrefsStore>,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<SessionView>,
        mpsc::UnboundedReceiver<ClientCommand>,
        &'a mut VisualTestContext,
    ) {
        // Nothing runs on it, because the view gets a connection.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let env = Rc::new(SessionEnv {
            runtime: runtime.handle().clone(),
            identity: DeviceIdentity::generate(),
            device_name: "laptop".into(),
            decoder: None,
            files,
            toolbar,
            store: Store::at(folder.into()),
        });
        let (client, commands) = IrisClient::for_test();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let connection = Connection {
                gamepads: SessionGamepads::new(client.sender().downgrade()),
                client,
                capture: capture.bridge(),
                updates: Task::ready(()),
                pictures: Task::ready(()),
            };
            let target = SessionTarget {
                name: "desk".into(),
                address: "desk:7890".into(),
                candidates: Vec::new(),
                pinned_cert: None,
            };
            SessionView::with_connection(env, target, Arc::default(), connection, window, cx)
        });
        cx.simulate_resize(gpui::size(px(800.), px(600.)));
        view.update_in(cx, |view, window, _| {
            window.activate_window();
            view.phase = Phase::Live;
            view.hud.collapsed = true;
        });
        (view, commands, cx)
    }

    /// Toggles have to reach the threads that follow them.
    #[gpui::test]
    fn mute_and_clipboard_toggles_apply_at_once(cx: &mut TestAppContext) {
        let (view, _commands, cx) = live_view(None, cx);
        let (muted, guard) = view.read_with(cx, |view, _| {
            (view.muted.clone(), view.clipboard_guard.clone())
        });
        let state = || (muted.load(Relaxed), clipboard::lock(&guard).enabled);
        assert_eq!(state(), (false, true));
        view.update(cx, |view, cx| {
            view.toggle_mute(cx);
            view.toggle_clipboard(cx);
        });
        assert_eq!(state(), (true, false));
        view.update(cx, |view, cx| {
            view.toggle_mute(cx);
            view.toggle_clipboard(cx);
        });
        assert_eq!(state(), (false, true));
    }

    #[gpui::test]
    fn the_microphone_is_off_until_asked_for_and_after_a_lost_link(cx: &mut TestAppContext) {
        let (view, _commands, cx) = live_view(None, cx);
        let cable = Capabilities::MIC | Capabilities::MIC_VIRTUAL_DEVICE;
        connect_with(&view, Capabilities::default(), cx);
        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            cx.notify();
        });
        click("audio-menu", cx);
        assert!(cx.debug_bounds("mic").is_none(), "the host lacks it");
        connect_with(&view, cable, cx);
        assert!(cx.debug_bounds("mic").is_some());
        assert!(cx.debug_bounds("mic-badge").is_none());

        let turn_on = |cx: &mut VisualTestContext| {
            view.update(cx, |view, cx| {
                view.mic = Some((Microphone::for_test(), Task::ready(())));
                cx.notify();
            });
            cx.run_until_parked();
        };
        turn_on(cx);
        assert!(cx.debug_bounds("mic-badge").is_some());
        click("mic", cx);
        assert!(view.read_with(cx, |view, _| view.mic.is_none()));

        turn_on(cx);
        // Also without any items in the collapsed toolbar.
        view.update(cx, |view, cx| {
            view.hud.collapsed = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("mic-badge").is_some());
        let reason = "gone".into();
        let lost = ClientEvent::Reconnecting { attempt: 1, reason };
        client_event(&view, lost, cx);
        connect_with(&view, cable, cx);
        assert!(view.read_with(cx, |view, _| view.mic.is_none()));
        assert!(cx.debug_bounds("mic-badge").is_none());

        turn_on(cx);
        client_event(&view, ClientEvent::Disconnected("bye".into()), cx);
        assert!(view.read_with(cx, |view, _| view.mic.is_none()));
    }

    #[gpui::test]
    fn the_microphone_needs_a_virtual_cable_on_the_host(cx: &mut TestAppContext) {
        let (view, _commands, cx) = live_view(None, cx);
        connect_with(&view, Capabilities::MIC, cx);
        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            cx.notify();
        });
        click("audio-menu", cx);
        click("mic", cx);
        assert!(view.read_with(cx, |view, _| view.mic.is_none()));

        for (os, cable) in [
            (Some(HostOs::Windows), "VB-CABLE on"),
            (Some(HostOs::MacOs), "BlackHole on"),
            (None, "VB-CABLE (Windows) or BlackHole (macOS) on"),
        ] {
            assert!(mic_needs(os).contains(cable), "{os:?}");
        }
    }

    #[gpui::test]
    fn the_toolbar_unlocks_the_host(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        for (state, marked) in [
            (DesktopState::UserDesktop, false),
            (DesktopState::LockScreen, true),
            (DesktopState::SecureUac, true),
            (DesktopState::UserDesktop, false),
        ] {
            view.update_in(cx, |view, window, cx| {
                let event = ClientEvent::DesktopStateChanged(state);
                view.handle_update(Update::Client(event), window, cx);
            });
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("desktop-badge").is_some(), marked);
        }
        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            view.hud.capabilities = Capabilities::REMOTE_UNLOCK_SAS;
            cx.notify();
        });
        cx.run_until_parked();
        // Focus moves on the way, which releases held keys.
        commands(&mut receiver);
        assert!(cx.debug_bounds("sas").is_none());
        click("host-menu", cx);
        click("menu-sas", cx);
        assert!(commands(&mut receiver).contains(&ClientCommand::SendSas));
        assert!(cx.debug_bounds("menu").is_none());

        client_event(
            &view,
            ClientEvent::DesktopStateChanged(DesktopState::LockScreen),
            cx,
        );
        click("sas", cx);
        assert!(commands(&mut receiver).contains(&ClientCommand::SendSas));
    }

    const DESKTOP: &str = r"C:\Users\me\Desktop";

    /// Notes the requests, and answers those for listings.
    struct FakeFiles(mpsc::UnboundedSender<FileTransferRequest>);

    impl FileTransferBridge for FakeFiles {
        fn open(
            &self,
            _: FileSession,
            events: mpsc::UnboundedSender<FileTransferEvent>,
        ) -> FileRequests {
            let requests = self.0.clone();
            Box::new(move |request| {
                if let FileTransferRequest::List(path) = &request {
                    let desktop = Shortcut {
                        label: "Desktop".into(),
                        path: DESKTOP.into(),
                    };
                    let listing = Ok(Listing {
                        current_path: path.clone(),
                        parent_path: None,
                        shortcuts: vec![desktop],
                        entries: Vec::new(),
                    });
                    let path = path.clone();
                    let _ = events.send(FileTransferEvent::Listed { path, listing });
                }
                requests.send(request).unwrap();
            })
        }
    }

    #[gpui::test]
    fn files_dropped_on_the_screen_are_uploaded(cx: &mut TestAppContext) {
        let (sender, mut requests) = mpsc::unbounded_channel();
        let (view, _commands, cx) = live_view(Some(Box::new(FakeFiles(sender))), cx);
        let drag_to = |cx: &mut VisualTestContext, x| {
            cx.run_until_parked();
            let position = point(px(x), px(300.));
            let paths = ExternalPaths(["a.txt".into(), "b.txt".into()].into_iter().collect());
            cx.simulate_event(FileDropEvent::Entered { position, paths });
            FileDropEvent::Submit { position }
        };
        let mut asked = || std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
        let uploads = ["a.txt", "b.txt"].map(|from| FileTransferRequest::Upload {
            from: from.into(),
            to_folder: DESKTOP.into(),
        });

        // The host takes no files.
        let submit = drag_to(cx, 100.);
        cx.run_until_parked();
        assert!(cx.debug_bounds("drop-overlay").is_none());
        cx.simulate_event(submit);
        assert_eq!(asked(), []);

        view.update(cx, |view, cx| {
            view.file_session = Some(FileSession {
                address: "desk:7890".into(),
                cert_sha256: [0; 32],
                token: "t0k".into(),
            });
            cx.notify();
        });
        // Dropped before the host has told where its desktop is.
        let submit = drag_to(cx, 100.);
        cx.simulate_event(submit);
        cx.run_until_parked();
        let list = |path: &str| FileTransferRequest::List(path.into());
        let [a, b] = uploads.clone();
        assert_eq!(asked(), [list(""), list(DESKTOP), a, b]);
        assert!(cx.debug_bounds("drop-overlay").is_none());
        view.read_with(cx, |view, _| assert!(!view.hud.files_open));

        drag_to(cx, 100.);
        cx.run_until_parked();
        assert!(cx.debug_bounds("drop-overlay").is_some());
        view.read_with(cx, |view, cx| {
            let hint = view.files.as_ref().unwrap().read(cx).drop_hint();
            assert_eq!(hint, format!("Drop to upload to {DESKTOP}"));
        });
        cx.simulate_event(FileDropEvent::Exited);
        cx.run_until_parked();
        assert!(cx.debug_bounds("drop-overlay").is_none());
        assert_eq!(asked(), []);

        view.update_in(cx, |view, window, cx| view.toggle_view_only(window, cx));
        let submit = drag_to(cx, 100.);
        cx.run_until_parked();
        assert!(cx.debug_bounds("drop-overlay").is_none());
        cx.simulate_event(submit);
        assert_eq!(asked(), []);
        view.update_in(cx, |view, window, cx| view.toggle_view_only(window, cx));

        view.update_in(cx, |view, window, cx| view.toggle_files(window, cx));
        // The slide-in animation follows the real clock, so the drawer may not be at x = 700 yet.
        // Whichever is there takes the files.
        for x in [100., 700.] {
            let submit = drag_to(cx, x);
            cx.simulate_event(submit);
            assert_eq!(asked(), uploads);
        }

        view.update(cx, |view, cx| {
            view.phase = Phase::Reconnecting {
                attempt: 1,
                reason: "gone".into(),
            };
            cx.notify();
        });
        let submit = drag_to(cx, 100.);
        cx.simulate_event(submit);
        assert_eq!(asked(), []);
    }

    fn picture(display_gen: u32) -> VideoPicture {
        let bgra = vec![0; 1600 * 900 * 4];
        VideoPicture {
            display_gen,
            surface: VideoFrameSurface::from_bgra(1600, 900, bgra).unwrap(),
        }
    }

    /// The picture is 1600x900, so it takes 800x450 with bars of 75 above and below.
    #[gpui::test]
    fn input_reaches_the_host_only_while_the_screen_has_focus(cx: &mut TestAppContext) {
        let (view, mut commands, cx) = live_view(None, cx);
        view.update_in(cx, |view, window, cx| {
            view.show_picture(picture(9), window, cx);
            view.back_to_screen(window, cx);
        });
        cx.run_until_parked();
        sent(&mut commands);

        let move_to = |x, y| InputEvent::MouseMoveAbs {
            x,
            y,
            display_gen: 9,
        };
        let left = |down| InputEvent::MouseButton {
            button: MouseButton::Left,
            down,
        };
        let button = gpui::MouseButton::Left;
        let none = Modifiers::none();
        cx.simulate_mouse_down(point(px(400.), px(300.)), button, none);
        assert_eq!(sent(&mut commands), [move_to(0.5, 0.5), left(true)]);
        // Released on the lower bar: the drag ends at the picture's edge.
        cx.simulate_mouse_up(point(px(200.), px(590.)), button, none);
        assert_eq!(sent(&mut commands), [move_to(0.25, 1.0), left(false)]);
        cx.simulate_mouse_down(point(px(200.), px(590.)), button, none);
        assert_eq!(sent(&mut commands), []);

        let press = |cx: &mut VisualTestContext, keys| cx.simulate_keystrokes(keys);
        press(cx, "tab");
        assert_eq!(sent(&mut commands)[0], sym(0xFF09, true));
        cx.simulate_input("é");
        let text = InputEvent::TextInput { text: "é".into() };
        assert_eq!(sent(&mut commands), [text]);

        press(cx, "ctrl-alt-shift-g");
        assert!(sent(&mut commands).contains(&InputEvent::ReleaseAllKeys));
        view.update_in(cx, |view, window, _| {
            assert!(!view.input_active);
            assert!(view.hud_focus.is_focused(window));
        });
        press(cx, "x");
        assert_eq!(sent(&mut commands), []);
    }

    #[gpui::test]
    fn gamepads_go_only_to_the_focused_window_of_a_host_that_takes_them(cx: &mut TestAppContext) {
        let (view, _commands, cx) = live_view(None, cx);
        let active = |cx: &VisualTestContext| view.read_with(cx, |v, _| v.gamepads.is_active());
        connect_with(&view, Capabilities::default(), cx);
        assert!(!active(cx));
        connect_with(&view, Capabilities::GAMEPAD, cx);
        assert!(active(cx));
        // The toolbar is in the same window.
        view.update_in(cx, |view, window, cx| view.hud_focus.focus(window, cx));
        cx.run_until_parked();
        assert!(active(cx));
        cx.deactivate_window();
        assert!(!active(cx));
        view.update_in(cx, |_, window, _| window.activate_window());
        cx.run_until_parked();
        assert!(active(cx));
        let reason = "gone".into();
        let lost = ClientEvent::Reconnecting { attempt: 1, reason };
        client_event(&view, lost, cx);
        assert!(!active(cx));
    }

    fn commands(receiver: &mut mpsc::UnboundedReceiver<ClientCommand>) -> Vec<ClientCommand> {
        std::iter::from_fn(|| receiver.try_recv().ok()).collect()
    }

    fn released(mode: InputMode) -> [ClientCommand; 2] {
        [
            ClientCommand::SendInput(InputEvent::ReleaseAllKeys),
            ClientCommand::SetInputMode(mode),
        ]
    }

    fn captured(view: &Entity<SessionView>, event: CapturedEvent, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.handle_update(Update::Capture(event), window, cx);
        });
        cx.run_until_parked();
    }

    fn mode(view: &Entity<SessionView>, cx: &VisualTestContext) -> CaptureMode {
        view.read_with(cx, |view, _| view.hud.capture_mode())
    }

    /// A focused live view with the given toggles on, and nothing recorded yet.
    fn capturing_view<'a>(
        hotkeys: bool,
        game: bool,
        capture: &FakeCapture,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<SessionView>,
        mpsc::UnboundedReceiver<ClientCommand>,
        &'a mut VisualTestContext,
    ) {
        let (view, mut receiver, cx) = live_view_with(None, capture, cx);
        view.update_in(cx, |view, window, cx| {
            view.back_to_screen(window, cx);
            if hotkeys {
                view.toggle_hotkeys(window, cx);
            }
            if game {
                view.start_game_mode(window, cx);
            }
        });
        cx.run_until_parked();
        capture.take();
        commands(&mut receiver);
        (view, receiver, cx)
    }

    #[gpui::test]
    fn keys_the_capture_missed_reach_the_host(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(true, false, &capture, cx);
        let mut sent = |hides_keys, cx: &mut VisualTestContext| {
            view.update(cx, |view, _| view.capture_hides_keys = hides_keys);
            cx.simulate_keystrokes("enter");
            cx.simulate_input("é");
            commands(&mut receiver)
        };
        assert_eq!(sent(false, cx), []);
        let text = InputEvent::TextInput { text: "é".into() };
        assert_eq!(
            sent(true, cx),
            [
                ClientCommand::SendInput(sym(0xFF0D, true)),
                ClientCommand::SendInput(text),
            ]
        );
        // The host would refuse them.
        view.update_in(cx, |view, window, cx| view.start_game_mode(window, cx));
        commands(&mut receiver);
        cx.simulate_keystrokes("enter");
        assert_eq!(commands(&mut receiver), []);
    }

    #[gpui::test]
    fn swapping_ctrl_and_cmd_leaves_nothing_held_and_the_escape_chord_alone(
        cx: &mut TestAppContext,
    ) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(false, false, &capture, cx);
        const CONTROL_L: u32 = 0xFFE3;
        const SUPER_L: u32 = 0xFFEB;
        let control = Modifiers::control();
        cx.simulate_modifiers_change(control);
        assert_eq!(sent(&mut receiver), [sym(CONTROL_L, true)]);

        // Ctrl is still down on this device.
        view.update_in(cx, |view, window, cx| view.toggle_swap_ctrl_cmd(window, cx));
        assert_eq!(sent(&mut receiver), [InputEvent::ReleaseAllKeys]);
        cx.simulate_modifiers_change(Modifiers::none());
        assert_eq!(sent(&mut receiver), []);

        cx.simulate_modifiers_change(control);
        cx.simulate_modifiers_change(Modifiers::none());
        assert_eq!(
            sent(&mut receiver),
            [sym(SUPER_L, true), sym(SUPER_L, false)]
        );

        view.update_in(cx, |view, window, cx| view.start_game_mode(window, cx));
        cx.simulate_keystrokes("cmd-alt-shift-g");
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);
        cx.simulate_keystrokes("ctrl-alt-shift-g");
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
    }

    #[gpui::test]
    fn toggles_drive_the_capture_and_the_host(cx: &mut TestAppContext) {
        use CaptureCall::{Attached, Focused, Mode};
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(false, false, &capture, cx);

        view.update_in(cx, |view, window, cx| view.toggle_hotkeys(window, cx));
        assert_eq!(
            capture.take(),
            [
                Attached(WindowHandle::None),
                Focused(true),
                Mode(CaptureMode::HotkeysOnly)
            ]
        );
        assert_eq!(commands(&mut receiver), released(InputMode::Desktop));

        view.update_in(cx, |view, window, cx| view.start_game_mode(window, cx));
        assert_eq!(capture.take(), [Mode(CaptureMode::GameMode)]);
        assert_eq!(commands(&mut receiver), released(InputMode::Game));

        captured(&view, CapturedEvent::EscapeChordTriggered, cx);
        assert_eq!(capture.take(), [Mode(CaptureMode::HotkeysOnly)]);
        assert_eq!(commands(&mut receiver), released(InputMode::Desktop));

        view.update_in(cx, |view, window, cx| view.toggle_hotkeys(window, cx));
        assert_eq!(capture.take(), [Mode(CaptureMode::Disabled)]);
        assert_eq!(commands(&mut receiver), released(InputMode::Desktop));
    }

    #[gpui::test]
    fn the_escape_chord_releases_one_mode_at_a_time(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(true, true, &capture, cx);
        let toast = |cx: &VisualTestContext| {
            view.read_with(cx, |view, _| {
                view.toast.as_ref().map(|toast| toast.text.clone())
            })
        };

        captured(&view, CapturedEvent::EscapeChordTriggered, cx);
        assert_eq!(mode(&view, cx), CaptureMode::HotkeysOnly);
        assert_eq!(
            toast(cx).as_deref(),
            Some("Pointer Lock released — Ctrl+Alt+Shift+G")
        );
        // The remote screen keeps the keyboard.
        assert!(view.read_with(cx, |view, _| view.input_active));

        captured(&view, CapturedEvent::EscapeChordTriggered, cx);
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
        assert!(!view.read_with(cx, |view, _| view.input_active));
        assert!(toast(cx).is_some());
        cx.executor().advance_clock(TOAST_TIME);
        cx.run_until_parked();
        assert_eq!(toast(cx), None);

        // One that was still on its way when the capture ended.
        commands(&mut receiver);
        captured(&view, CapturedEvent::EscapeChordTriggered, cx);
        assert_eq!(commands(&mut receiver), []);
        assert_eq!(toast(cx), None);
    }

    fn client_event(view: &Entity<SessionView>, event: ClientEvent, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.handle_update(Update::Client(event), window, cx);
        });
        cx.run_until_parked();
    }

    fn connected_again() -> ClientEvent {
        ClientEvent::Connected(ConnectedHost {
            name: "desk".into(),
            address: "desk:7890".into(),
            advertised_addresses: Vec::new(),
            mac_addresses: Vec::new(),
            device_id: DeviceIdentity::generate().device_id(),
            // Without the clipboard, which would be this machine's.
            capabilities: Capabilities::GAME_MODE
                | Capabilities::AUTO_GAME_MODE
                | Capabilities::FILE_TRANSFER,
            cert_sha256: [0; 32],
            session_token: Some("new".into()),
        })
    }

    #[gpui::test]
    fn a_lost_link_frees_the_pointer_until_the_client_is_back(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(true, true, &capture, cx);
        view.update_in(cx, |view, window, cx| {
            view.show_picture(picture(1), window, cx);
        });
        for attempt in [1, 2] {
            let reason = "gone".into();
            client_event(&view, ClientEvent::Reconnecting { attempt, reason }, cx);
            assert!(cx.debug_bounds("reconnecting").is_some());
            assert!(cx.debug_bounds("expand").is_none());
        }
        assert_eq!(
            capture.take(),
            [
                CaptureCall::Focused(false),
                CaptureCall::Mode(CaptureMode::HotkeysOnly)
            ]
        );
        assert!(view.read_with(cx, |view, _| view.picture.is_some() && !view.is_live()));
        // The client gives the host the last mode it was told.
        assert_eq!(commands(&mut receiver), released(InputMode::Desktop));
        cx.simulate_click(point(px(100.), px(100.)), Modifiers::none());
        cx.simulate_keystrokes("x");
        assert_eq!(commands(&mut receiver), []);

        client_event(&view, connected_again(), cx);
        assert!(cx.debug_bounds("reconnecting").is_none());
        assert!(cx.debug_bounds("expand").is_some());
        assert_eq!(capture.take(), [CaptureCall::Focused(true)]);
        assert!(view.read_with(cx, |view, _| view.is_live() && view.input_active));
    }

    /// Connects to a host with displays "id1", the primary one, and "id2".
    fn connect_with(
        view: &Entity<SessionView>,
        capabilities: Capabilities,
        cx: &mut VisualTestContext,
    ) {
        let ClientEvent::Connected(mut host) = connected_again() else {
            unreachable!()
        };
        host.capabilities = capabilities;
        client_event(view, ClientEvent::Connected(host), cx);
        client_event(view, ClientEvent::DisplayList(displays(2)), cx);
    }

    /// Without the clipboard, which would be this machine's.
    const NO_CLIPBOARD: Capabilities = Capabilities(!Capabilities::CLIPBOARD.0);

    #[gpui::test]
    fn choices_are_kept_for_the_next_session_with_the_host(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        let device = SavedDevice {
            name: "desk".into(),
            os: None,
            address: "desk:7890".into(),
            alternate_addresses: Vec::new(),
            mac_addresses: Vec::new(),
            cert_sha256: [0; 32],
            prefs: HostSessionPrefs::default(),
            custom_name: false,
        };
        store.save_devices(&[device]).unwrap();
        let toolbar = cx.new(|_| ToolbarPrefsStore::load(dir.path()));
        let open = |cx: &mut TestAppContext| {
            let (view, receiver, cx) = live_view_at(
                dir.path(),
                None,
                &FakeCapture::default(),
                toolbar.clone(),
                cx,
            );
            (view, receiver, cx.clone())
        };

        let (view, mut receiver, mut window) = open(cx);
        connect_with(&view, NO_CLIPBOARD, &mut window);
        // Nothing but the defaults was saved.
        let restored = commands(&mut receiver);
        let hevc = ClientCommand::SetVideoCodec(VideoCodec::Hevc);
        let awake = ClientCommand::SetKeepHostAwake(true);
        assert!(restored.contains(&awake), "{restored:?}");
        let defaults = [
            ClientCommand::SetFollowMode(FollowMode::Off),
            hevc.clone(),
            awake,
        ];
        let sends_input = |c: &ClientCommand| matches!(c, ClientCommand::SendInput(_));
        assert!(
            restored
                .iter()
                .all(|c| sends_input(c) || defaults.contains(c)),
            "{restored:?}"
        );
        view.update_in(&mut window, |view, window, cx| {
            view.select_display("id2".into(), window, cx);
            view.set_follow_mode(FollowMode::Cursor, cx);
            view.toggle_host_cursor(cx);
            view.toggle_clipboard(cx);
            view.toggle_hotkeys(window, cx);
            view.toggle_auto_game_mode(window, cx);
            view.toggle_swap_ctrl_cmd(window, cx);
            view.toggle_mute(cx);
            view.set_video_codec(VideoCodecPref::Hevc, cx);
            view.set_media_transport(MediaTransportPref::Tcp, cx);
            view.set_stream_quality(StreamQuality::Sharp, cx);
            view.set_target_fps(120, cx);
            view.set_bitrate_limit(50, cx);
            view.toggle_match_resolution(cx);
            view.toggle_keep_client_awake(cx);
            view.toggle_keep_host_awake(cx);
            view.toggle_stats(cx);
            view.hud.collapsed = false;
        });
        click("audio-menu", &mut window);
        click("host-mute", &mut window);
        click("fullscreen", &mut window);
        let mute = ClientCommand::SetHostAudioMute(true);
        let cursor = ClientCommand::SetShowHostCursor(true);
        let sent = commands(&mut receiver);
        assert!(sent.contains(&mute) && sent.contains(&cursor), "{sent:?}");
        let chosen = HostSessionPrefs {
            display_id: Some("id2".into()),
            follow_mode: FollowMode::Cursor,
            clipboard_enabled: false,
            capture_hotkeys: true,
            auto_game_mode: false,
            audio_muted: true,
            host_audio_muted: true,
            fullscreen: true,
            show_host_cursor: true,
            swap_ctrl_cmd: true,
            video_codec: VideoCodecPref::Hevc,
            media_transport: MediaTransportPref::Tcp,
            stream_quality: StreamQuality::Sharp,
            keep_client_awake: false,
            keep_host_awake: false,
            show_stats: true,
            target_fps: 120,
            bitrate_limit: 50,
            match_resolution: true,
        };
        assert_eq!(store.load_host_prefs("desk:7890"), chosen);
        // The escape chord is not a choice for the next session.
        captured(&view, CapturedEvent::EscapeChordTriggered, &mut window);
        assert_eq!(store.load_host_prefs("desk:7890"), chosen);

        let (view, mut receiver, mut window) = open(cx);
        connect_with(&view, NO_CLIPBOARD, &mut window);
        let sent = commands(&mut receiver);
        let second = ClientCommand::SelectDisplay("id2".into());
        for command in [
            ClientCommand::SetFollowMode(FollowMode::Cursor),
            mute,
            cursor,
            hevc,
            ClientCommand::SetStreamQuality(StreamQuality::Sharp),
            ClientCommand::SetTargetFps(120),
            ClientCommand::SetBitrateLimit(50),
            second,
        ] {
            assert!(sent.contains(&command), "{command:?} is not in {sent:?}");
        }
        view.read_with(&window, |view, _| {
            assert_eq!(view.hud.follow_mode, FollowMode::Cursor);
            assert_eq!(view.hud.media_transport, MediaTransportPref::Tcp);
            assert_eq!(view.hud.stream_quality, StreamQuality::Sharp);
            assert_eq!(view.hud.capture_mode(), CaptureMode::HotkeysOnly);
            assert!(!view.hud.auto_game_mode && view.hud.host_audio_muted);
            assert!(view.hud.show_host_cursor && view.keys.swap_ctrl_cmd);
            assert!(!view.clipboard_enabled() && view.muted.load(Relaxed));
            assert!(!view.hud.keep_host_awake && view.keep_awake.is_none());
            assert!(view.shows_stats());
        });

        // After a lost link the session goes on as it was, whatever is saved. The client restores
        // the host's side.
        store
            .save_host_prefs("desk:7890", &HostSessionPrefs::default())
            .unwrap();
        connect_with(&view, NO_CLIPBOARD, &mut window);
        let sent = commands(&mut receiver);
        assert!(sent.iter().all(sends_input), "{sent:?}");
        view.read_with(&window, |view, _| {
            assert!(view.hud.capture_hotkeys && view.muted.load(Relaxed));
        });

        // A host without these features, and without that display, is not asked for them.
        let mut gone = chosen.clone();
        gone.display_id = Some("id3".into());
        store.save_host_prefs("desk:7890", &gone).unwrap();
        let (view, mut receiver, mut window) = open(cx);
        connect_with(&view, Capabilities::default(), &mut window);
        let sent = commands(&mut receiver);
        assert!(sent.iter().all(sends_input), "{sent:?}");
        // What it cannot do stays chosen.
        view.update(&mut window, |view, cx| view.toggle_mute(cx));
        gone.audio_muted = false;
        // This window never was fullscreen.
        gone.fullscreen = false;
        assert_eq!(store.load_host_prefs("desk:7890"), gone);
    }

    #[gpui::test]
    fn the_host_hears_the_size_of_the_window_once_it_stays(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        // Not saved, because there is no such host, but kept while the view exists.
        connect_with(&view, Capabilities::MATCH_RESOLUTION, cx);
        let scale = cx.update(|window, _| window.scale_factor());
        let pixels = |width: f32, height: f32| ClientCommand::SetPreferredResolution {
            width: (width * scale) as u32,
            height: (height * scale) as u32,
        };
        let mut sent = || {
            let mut sent = commands(&mut receiver);
            sent.retain(|c| matches!(c, ClientCommand::SetPreferredResolution { .. }));
            sent
        };
        let resize = |width, height, cx: &mut VisualTestContext| {
            cx.simulate_resize(gpui::size(px(width), px(height)));
            cx.run_until_parked();
        };
        let wait = |cx: &mut VisualTestContext| {
            cx.executor().advance_clock(RESIZE_WAIT);
            cx.run_until_parked();
        };
        // Off at first.
        resize(900., 600., cx);
        wait(cx);
        assert_eq!(sent(), []);

        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            cx.notify();
        });
        click("view-menu", cx);
        click("match-resolution", cx);
        assert_eq!(sent(), [pixels(900., 600.)]);
        for width in [1000., 1100., 1200.] {
            resize(width, 700., cx);
            cx.executor().advance_clock(RESIZE_WAIT / 2);
        }
        assert_eq!(sent(), []);
        wait(cx);
        assert_eq!(sent(), [pixels(1200., 700.)]);

        // Turned off before a new size has reached the host.
        resize(900., 600., cx);
        view.update(cx, |view, cx| view.toggle_match_resolution(cx));
        wait(cx);
        assert_eq!(sent(), [pixels(0., 0.)]);

        connect_with(&view, Capabilities::default(), cx);
        assert!(cx.debug_bounds("keep-client-awake").is_some());
        assert!(cx.debug_bounds("match-resolution").is_none());
    }

    #[gpui::test]
    fn the_screen_stays_awake_only_while_connected_and_wanted(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        let awake =
            |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.keep_awake.is_some());
        connect_with(&view, Capabilities::KEEP_AWAKE, cx);
        assert!(awake(cx));
        let reason = "gone".into();
        client_event(&view, ClientEvent::Reconnecting { attempt: 1, reason }, cx);
        assert!(!awake(cx));
        connect_with(&view, Capabilities::KEEP_AWAKE, cx);
        assert!(awake(cx));

        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            cx.notify();
        });
        click("view-menu", cx);
        for on in [false, true] {
            click("keep-client-awake", cx);
            assert_eq!(awake(cx), on);
        }
        click("host-menu", cx);
        commands(&mut receiver);
        for on in [false, true] {
            click("keep-host-awake", cx);
            let ask = ClientCommand::SetKeepHostAwake(on);
            assert_eq!(commands(&mut receiver), [ask]);
        }
        // An older host has nothing to switch.
        connect_with(&view, Capabilities::default(), cx);
        assert!(cx.debug_bounds("host-menu").is_none());
        assert!(cx.debug_bounds("menu").is_none());

        client_event(&view, ClientEvent::Disconnected("over".into()), cx);
        assert!(!awake(cx));
    }

    #[gpui::test]
    fn view_only_mode_lets_go_and_sends_no_input(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(true, true, &capture, cx);
        view.update_in(cx, |view, window, cx| {
            view.hud.capabilities = Capabilities::GAMEPAD | Capabilities::GAME_MODE;
            view.show_picture(picture(1), window, cx);
            view.toggle_view_only(window, cx);
            view.hud.collapsed = false;
        });
        cx.run_until_parked();
        assert_eq!(commands(&mut receiver), released(InputMode::Desktop));
        assert_eq!(capture.take(), [CaptureCall::Mode(CaptureMode::Disabled)]);
        assert!(!view.read_with(cx, |view, _| view.gamepads.is_active()));
        assert!(cx.debug_bounds("view-only-badge").is_some());

        // Not even for a game that takes the mouse.
        client_event(&view, ClientEvent::MouseGrabChanged(true), cx);
        click_screen(cx);
        cx.simulate_keystrokes("a tab");
        cx.simulate_input("é");
        let position = point(px(400.), px(300.));
        let delta = ScrollDelta::Lines(point(0., 3.));
        cx.simulate_event(ScrollEvent {
            position,
            delta,
            ..Default::default()
        });
        assert_eq!(commands(&mut receiver), []);
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
        // The toolbar still works, also collapsed, and says why nothing happens.
        view.update_in(cx, |view, window, cx| {
            view.select_display("id2".into(), window, cx);
            view.hud.collapsed = true;
        });
        cx.run_until_parked();
        let second = ClientCommand::SelectDisplay("id2".into());
        assert_eq!(commands(&mut receiver), [second]);
        assert!(cx.debug_bounds("view-only-badge").is_some());

        view.update_in(cx, |view, window, cx| view.toggle_view_only(window, cx));
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);
        assert!(view.read_with(cx, |view, _| view.gamepads.is_active()));
        assert!(cx.debug_bounds("view-only-badge").is_none());
    }

    #[gpui::test]
    fn the_menu_locks_the_host_and_asks_before_it_restarts(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        connect_with(&view, Capabilities::HOST_ACTIONS, cx);
        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            cx.notify();
        });
        let mut actions = || {
            let sent = commands(&mut receiver).into_iter();
            sent.filter_map(|command| match command {
                ClientCommand::HostAction(action) => Some(action),
                _ => None,
            })
            .collect::<Vec<_>>()
        };
        for (button, action) in [
            ("host-lock", HostAction::Lock),
            ("host-tasks", HostAction::TaskManager),
        ] {
            click("host-menu", cx);
            click(button, cx);
            assert_eq!(actions(), [action]);
            assert!(cx.debug_bounds("menu").is_none());
        }
        for (button, expected) in [
            ("cancel-restart", vec![]),
            ("confirm-restart", vec![HostAction::Restart]),
        ] {
            click("host-menu", cx);
            click("host-restart", cx);
            assert_eq!(actions(), []);
            click(button, cx);
            assert_eq!(actions(), expected);
            assert!(cx.debug_bounds("menu").is_none());
        }

        connect_with(&view, Capabilities::default(), cx);
        assert!(cx.debug_bounds("host-menu").is_none());
        click("view-menu", cx);
        assert!(cx.debug_bounds("fps-60").is_none());
    }

    #[gpui::test]
    fn the_privacy_screen_lasts_for_one_session(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        let on = |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.hud.privacy_screen);
        connect_with(&view, Capabilities::PRIVACY_SCREEN, cx);
        assert!(!on(cx));
        let sent = commands(&mut receiver);
        let asks = |c: &ClientCommand| matches!(c, ClientCommand::SetPrivacyScreen(_));
        assert!(!sent.iter().any(asks), "{sent:?}");

        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            cx.notify();
        });
        click("host-menu", cx);
        commands(&mut receiver);
        for enabled in [true, false, true] {
            click("privacy-screen", cx);
            let ask = ClientCommand::SetPrivacyScreen(enabled);
            assert_eq!(commands(&mut receiver), [ask]);
        }
        // The client asks for it again after a lost link.
        connect_with(&view, Capabilities::PRIVACY_SCREEN, cx);
        assert!(on(cx));
        // But not once someone at the host has ended it.
        commands(&mut receiver);
        client_event(&view, ClientEvent::PrivacyScreenEnded, cx);
        assert!(!on(cx));
        let off = ClientCommand::SetPrivacyScreen(false);
        assert_eq!(commands(&mut receiver), [off]);
        assert!(cx.debug_bounds("toast").is_some());
        connect_with(&view, Capabilities::default(), cx);
        assert!(cx.debug_bounds("privacy-screen").is_none());
    }

    #[gpui::test]
    fn reconnecting_can_be_cancelled(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        let reason = "gone".into();
        client_event(&view, ClientEvent::Reconnecting { attempt: 1, reason }, cx);
        drop(view);
        click("cancel", cx);
        assert!(cx.windows().is_empty());
        assert!(commands(&mut receiver).contains(&ClientCommand::Disconnect));
    }

    /// The host accepts file requests only with the token of the latest connection.
    #[gpui::test]
    fn the_file_drawer_moves_to_the_new_connection(cx: &mut TestAppContext) {
        let (sender, mut requests) = mpsc::unbounded_channel();
        let (view, _commands, cx) = live_view(Some(Box::new(FakeFiles(sender))), cx);
        client_event(&view, connected_again(), cx);
        view.update_in(cx, |view, window, cx| view.toggle_files(window, cx));
        let old = view.read_with(cx, |view, _| view.files.clone());
        while requests.try_recv().is_ok() {}

        client_event(&view, connected_again(), cx);
        view.read_with(cx, |view, _| {
            assert!(view.hud.files_open && view.files.is_some() && view.files != old);
        });
        let list = FileTransferRequest::List(String::new());
        assert_eq!(requests.try_recv(), Ok(list));
    }

    #[gpui::test]
    fn game_mode_follows_the_mouse_grab_of_the_host(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(false, false, &capture, cx);
        let grab = |grabbed, cx: &mut VisualTestContext| {
            client_event(&view, ClientEvent::MouseGrabChanged(grabbed), cx);
            mode(&view, cx)
        };
        assert_eq!(grab(true, cx), CaptureMode::GameMode);
        assert_eq!(commands(&mut receiver), released(InputMode::Game));
        assert_eq!(grab(false, cx), CaptureMode::Disabled);
        assert_eq!(commands(&mut receiver), released(InputMode::Desktop));

        // The user leaves the game's grab. The host reports it again after a reconnect.
        assert_eq!(grab(true, cx), CaptureMode::GameMode);
        captured(&view, CapturedEvent::EscapeChordTriggered, cx);
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
        client_event(&view, connected_again(), cx);
        assert_eq!(grab(true, cx), CaptureMode::Disabled);
        assert_eq!(grab(false, cx), CaptureMode::Disabled);
        assert_eq!(grab(true, cx), CaptureMode::GameMode);
        grab(false, cx);

        // Not while the user is in the toolbar or another window.
        view.update_in(cx, |view, window, cx| view.hud_focus.focus(window, cx));
        cx.run_until_parked();
        assert_eq!(grab(true, cx), CaptureMode::Disabled);
        grab(false, cx);

        view.update_in(cx, |view, window, cx| {
            view.toggle_auto_game_mode(window, cx)
        });
        assert_eq!(grab(true, cx), CaptureMode::Disabled);
        view.update_in(cx, |view, window, cx| view.start_game_mode(window, cx));
        assert_eq!(grab(false, cx), CaptureMode::GameMode);
    }

    fn click_screen(cx: &mut VisualTestContext) {
        cx.simulate_click(point(px(400.), px(300.)), Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_grab_from_before_the_screen_had_focus_starts_game_mode(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, _commands, cx) = live_view_with(None, &capture, cx);
        client_event(&view, ClientEvent::MouseGrabChanged(true), cx);
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
        view.update_in(cx, |view, window, cx| view.back_to_screen(window, cx));
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);
    }

    #[gpui::test]
    fn a_click_on_the_screen_returns_to_the_game_after_losing_focus(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(false, false, &capture, cx);
        view.update_in(cx, |view, window, cx| {
            view.show_picture(picture(1), window, cx);
        });
        client_event(&view, ClientEvent::MouseGrabChanged(true), cx);
        cx.deactivate_window();
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);

        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.input_active));
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
        commands(&mut receiver);
        click_screen(cx);
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);
        // The click itself is not for the game.
        assert_eq!(commands(&mut receiver), released(InputMode::Game));

        // The link breaks and comes back: the user never left.
        let reason = "gone".into();
        client_event(&view, ClientEvent::Reconnecting { attempt: 1, reason }, cx);
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
        client_event(&view, connected_again(), cx);
        client_event(&view, ClientEvent::MouseGrabChanged(true), cx);
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);
    }

    #[gpui::test]
    fn after_the_escape_chord_only_a_click_on_the_screen_returns_to_the_game(
        cx: &mut TestAppContext,
    ) {
        let capture = FakeCapture::default();
        let (view, _commands, cx) = capturing_view(false, false, &capture, cx);
        let grab = |grabbed, cx: &mut VisualTestContext| {
            client_event(&view, ClientEvent::MouseGrabChanged(grabbed), cx);
        };
        grab(true, cx);
        captured(&view, CapturedEvent::EscapeChordTriggered, cx);

        // Each of these gives the focus back to the screen.
        click("expand", cx);
        click("collapse", cx);
        view.update_in(cx, |view, window, cx| view.toggle_files(window, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.update(|window, _| window.refresh());
        // The game takes the mouse anew behind the user's back.
        view.update_in(cx, |view, window, cx| view.hud_focus.focus(window, cx));
        cx.run_until_parked();
        grab(false, cx);
        grab(true, cx);
        click("close-files", cx);
        cx.deactivate_window();
        cx.run_until_parked();
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.input_active));
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);

        click_screen(cx);
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);
    }

    #[gpui::test]
    fn a_click_on_the_screen_starts_game_mode_only_for_a_grab_it_may_follow(
        cx: &mut TestAppContext,
    ) {
        let capture = FakeCapture::default();
        let (view, _commands, cx) = capturing_view(false, false, &capture, cx);
        let toggle_auto = |cx: &mut VisualTestContext| {
            view.update_in(cx, |view, window, cx| {
                view.toggle_auto_game_mode(window, cx)
            });
            cx.run_until_parked();
        };
        client_event(&view, ClientEvent::MouseGrabChanged(true), cx);
        captured(&view, CapturedEvent::EscapeChordTriggered, cx);
        toggle_auto(cx);
        click_screen(cx);
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
        toggle_auto(cx);
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);

        client_event(&view, ClientEvent::MouseGrabChanged(false), cx);
        click_screen(cx);
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);

        // A capture that does not work is not tried again at every click.
        capture.broken.set(true);
        client_event(&view, ClientEvent::MouseGrabChanged(true), cx);
        capture.take();
        click_screen(cx);
        assert_eq!(capture.take(), []);
    }

    #[gpui::test]
    fn losing_focus_ends_game_mode_and_releases_keys(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(true, true, &capture, cx);
        // A loss from before the window became active again.
        captured(&view, CapturedEvent::FocusLost, cx);
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);

        cx.deactivate_window();
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), CaptureMode::HotkeysOnly);
        assert_eq!(
            capture.take(),
            [
                CaptureCall::Focused(false),
                CaptureCall::Mode(CaptureMode::HotkeysOnly)
            ]
        );
        assert_eq!(commands(&mut receiver), released(InputMode::Desktop));

        captured(&view, CapturedEvent::FocusLost, cx);
        assert_eq!(sent(&mut receiver), [InputEvent::ReleaseAllKeys]);
    }

    #[gpui::test]
    fn a_failed_capture_turns_the_toggles_off(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(false, false, &capture, cx);
        capture.broken.set(true);
        view.update_in(cx, |view, window, cx| view.start_game_mode(window, cx));
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
        assert!(view.read_with(cx, |view, _| view.capture_failure.is_some()));
        assert_eq!(
            commands(&mut receiver).last(),
            Some(&ClientCommand::SetInputMode(InputMode::Desktop))
        );

        capture.broken.set(false);
        view.update_in(cx, |view, window, cx| view.start_game_mode(window, cx));
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);
        assert!(view.read_with(cx, |view, _| view.capture_failure.is_none()));
    }

    #[gpui::test]
    fn closing_or_ending_the_session_drops_the_capture(cx: &mut TestAppContext) {
        for (close, game) in [(false, false), (false, true), (true, false), (true, true)] {
            let capture = FakeCapture::default();
            let (view, mut receiver, cx) = capturing_view(true, game, &capture, cx);
            if close {
                // Only the window keeps the view, as in the app.
                drop(view);
                cx.update(|window, _| window.remove_window());
            } else {
                view.update(cx, |view, cx| view.ended("gone".into(), cx));
                assert_eq!(mode(&view, cx), CaptureMode::Disabled);
            }
            cx.run_until_parked();
            assert_eq!(capture.take().last(), Some(&CaptureCall::Dropped));
            let sent = commands(&mut receiver);
            for command in released(InputMode::Desktop) {
                assert!(sent.contains(&command), "{sent:?}");
            }
            assert_eq!(sent.contains(&ClientCommand::Disconnect), close);
        }
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn displays(count: usize) -> Vec<DisplayInfo> {
        (1..=count)
            .map(|number| DisplayInfo {
                id: format!("id{number}"),
                name: format!("Display {number}"),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                scale_factor: 1.0,
                is_primary: number == 1,
            })
            .collect()
    }

    /// Keeps the preferences in `dir` from now on.
    fn set_prefs(
        view: &Entity<SessionView>,
        dir: &Path,
        prefs: ToolbarPrefs,
        cx: &mut VisualTestContext,
    ) {
        let toolbar = view.read_with(cx, |view, _| view.env.toolbar.clone());
        toolbar.update(cx, |toolbar, cx| {
            *toolbar = ToolbarPrefsStore::load(dir);
            toolbar.save(prefs, cx).unwrap();
        });
        cx.run_until_parked();
    }

    fn bounds(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("no {selector}"))
    }

    #[gpui::test]
    fn the_toolbar_docks_at_every_border(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, _commands, cx) = live_view(None, cx);
        view.update(cx, |view, _| {
            view.hud.collapsed = false;
            view.hud.capabilities = Capabilities(u32::MAX);
            view.hud.desktop_state = DesktopState::SecureUac;
            view.hud.displays = displays(3);
        });
        for edge in [
            ToolbarEdge::Top,
            ToolbarEdge::Bottom,
            ToolbarEdge::Left,
            ToolbarEdge::Right,
        ] {
            for files_open in [false, true] {
                view.update(cx, |view, _| view.hud.files_open = files_open);
                let prefs = ToolbarPrefs {
                    edge,
                    ..Default::default()
                };
                // Saved again as something else first, so that the view is told.
                set_prefs(
                    &view,
                    dir.path(),
                    ToolbarPrefs {
                        position: 0.1,
                        ..prefs
                    },
                    cx,
                );
                set_prefs(&view, dir.path(), prefs, cx);
                let right = if files_open {
                    800. - files_drawer::WIDTH
                } else {
                    800.
                };
                let bar = bounds("toolbar", cx);
                let (first, second) = (bounds("monitor-1", cx), bounds("monitor-2", cx));
                let divider = bounds("divider-1", cx).size;
                let gap = match edge {
                    ToolbarEdge::Top => bar.top(),
                    ToolbarEdge::Bottom => px(600.) - bar.bottom(),
                    ToolbarEdge::Left => bar.left(),
                    ToolbarEdge::Right => px(right) - bar.right(),
                };
                assert_eq!(gap, px(10.), "{edge:?} {bar:?}");
                assert!(bar.left() >= px(0.) && bar.right() <= px(right), "{bar:?}");
                assert!(bar.top() >= px(0.) && bar.bottom() <= px(600.), "{bar:?}");
                if edge.is_vertical() {
                    assert!(bar.size.width < px(60.), "{bar:?}");
                    assert_eq!(first.left(), second.left());
                    assert!(first.bottom() < second.top());
                    assert_eq!(divider, gpui::size(px(18.), px(1.)));
                } else {
                    assert_eq!(bar.size.height, px(36.));
                    assert_eq!(first.top(), second.top());
                    assert!(first.right() < second.left());
                    assert_eq!(divider, gpui::size(px(1.), px(18.)));
                }
            }
        }
    }

    #[gpui::test]
    fn stream_details_leave_out_what_is_not_known(cx: &mut TestAppContext) {
        let (view, _receiver, cx) = live_view(None, cx);
        view.update_in(cx, |view, window, cx| {
            let mut stats = StreamStats {
                fps: 59.9,
                bitrate_kbps: 14_200,
                encode_ms: 0.0,
                codec: VideoCodec::Hevc,
            };
            assert_eq!(view.stream_details(), "TCP");
            view.hud.apply(&ClientEvent::StreamStats(stats));
            view.hud.apply(&ClientEvent::Pong { rtt_ms: 0.2 });
            assert_eq!(
                view.stream_details(),
                "60 fps · 14.2 Mbps · HEVC · TCP · RTT <1 ms"
            );
            stats.encode_ms = 1.41;
            view.hud.apply(&ClientEvent::StreamStats(stats));
            view.hud.apply(&ClientEvent::Pong { rtt_ms: 4.2 });
            view.hud
                .apply(&ClientEvent::MediaTransport(MediaTransport::Quic));
            view.show_picture(picture(1), window, cx);
            assert_eq!(
                view.stream_details(),
                "60 fps · 14.2 Mbps · HEVC · QUIC · 1600×900 · Enc 1.4 ms · RTT 4 ms"
            );
        });
    }

    #[gpui::test]
    fn statistics_show_in_a_free_corner_only_when_wanted(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, mut receiver, cx) = live_view(None, cx);
        // The smallest size the window can have.
        cx.simulate_resize(gpui::size(px(860.), px(520.)));
        connect_with(&view, NO_CLIPBOARD, cx);
        view.update_in(cx, |view, window, cx| {
            view.hud.collapsed = false;
            view.hud.capabilities = Capabilities(u32::MAX);
            view.show_picture(picture(1), window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("stats-hud").is_none());
        click("view-menu", cx);
        // The longest menu fits without scrolling.
        let (menu, last) = (bounds("menu", cx), bounds("keep-client-awake", cx));
        assert!(last.bottom() < menu.bottom(), "{last:?} {menu:?}");
        assert!(menu.bottom() <= px(520.), "{menu:?}");
        click("show-stats", cx);
        click("view-menu", cx);

        for edge in [
            ToolbarEdge::Top,
            ToolbarEdge::Bottom,
            ToolbarEdge::Left,
            ToolbarEdge::Right,
        ] {
            for position in [0.05, 0.95] {
                let prefs = ToolbarPrefs {
                    edge,
                    position,
                    ..Default::default()
                };
                set_prefs(&view, dir.path(), prefs, cx);
                let (hud, bar) = (bounds("stats-hud", cx), bounds("toolbar", cx));
                assert!(!hud.intersects(&bar), "{edge:?}: {hud:?} {bar:?}");
                assert!(hud.right() <= px(850.) && hud.right() > px(780.), "{hud:?}");
                assert!(hud.bottom() <= px(510.) && hud.top() > px(420.), "{hud:?}");

                // A menu moves neither it nor a toast.
                view.update(cx, |view, cx| {
                    view.show_toast("Hotkeys released".into(), cx)
                });
                cx.run_until_parked();
                let toast = bounds("toast", cx);
                assert!(!toast.intersects(&bar) && !toast.intersects(&hud));
                click("view-menu", cx);
                assert!(cx.debug_bounds("menu").is_some());
                assert_eq!((bounds("stats-hud", cx), bounds("toast", cx)), (hud, toast));
                click("view-menu", cx);
            }
        }

        // Clicks on it reach the host.
        commands(&mut receiver);
        click("stats-hud", cx);
        let clicked = sent(&mut receiver)
            .iter()
            .any(|event| matches!(event, InputEvent::MouseButton { .. }));
        assert!(clicked);

        let reason = "gone".into();
        client_event(&view, ClientEvent::Reconnecting { attempt: 1, reason }, cx);
        assert!(cx.debug_bounds("stats-hud").is_none());
        connect_with(&view, NO_CLIPBOARD, cx);
        assert!(cx.debug_bounds("stats-hud").is_some());
        click("view-menu", cx);
        click("show-stats", cx);
        assert!(cx.debug_bounds("stats-hud").is_none());
    }

    #[gpui::test]
    fn a_collapsed_toolbar_shows_only_the_chosen_items(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, mut receiver, cx) = live_view(None, cx);
        view.update(cx, |view, _| {
            view.hud.displays = displays(2);
            view.hud.capture_hotkeys = true;
        });
        let none = CollapsedItems {
            monitors: false,
            stats: false,
            capture_status: false,
            disconnect: false,
        };
        let shown = [
            "grip",
            "expand",
            "monitor-2",
            "capture-status",
            "disconnect",
        ];
        for edge in [ToolbarEdge::Top, ToolbarEdge::Right] {
            let choose = |collapsed_items, cx: &mut VisualTestContext| {
                let prefs = ToolbarPrefs {
                    edge,
                    collapsed_items,
                    ..Default::default()
                };
                set_prefs(&view, dir.path(), prefs, cx);
                shown.map(|selector| cx.debug_bounds(selector).is_some())
            };
            // The statistics that older versions had here leave no empty bar behind.
            let stats = CollapsedItems {
                stats: true,
                ..none
            };
            assert_eq!(choose(stats, cx), [false; 5]);
            assert_eq!(choose(none, cx), [false; 5]);
            let expected = if edge.is_vertical() {
                gpui::size(px(6.), px(44.))
            } else {
                gpui::size(px(44.), px(6.))
            };
            assert_eq!(bounds("handle-bar", cx).size, expected);

            let monitors = CollapsedItems {
                monitors: true,
                ..none
            };
            let shown = choose(monitors, cx);
            assert_eq!(shown, [true, true, true, false, false]);
            assert!(cx.debug_bounds("handle").is_none());
            commands(&mut receiver);
            click("monitor-2", cx);
            let second = ClientCommand::SelectDisplay("id2".into());
            assert!(commands(&mut receiver).contains(&second));

            let others = CollapsedItems {
                capture_status: true,
                disconnect: true,
                ..none
            };
            let shown = choose(others, cx);
            assert_eq!(shown, [true, true, false, true, true]);
        }
        set_prefs(
            &view,
            dir.path(),
            ToolbarPrefs {
                collapsed_items: none,
                ..Default::default()
            },
            cx,
        );
        click("handle", cx);
        assert!(cx.debug_bounds("toolbar").is_some());
    }

    #[gpui::test]
    fn the_toolbar_can_be_dragged_to_any_border(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, mut receiver, cx) = live_view(None, cx);
        let button = gpui::MouseButton::Left;
        let saved = || ToolbarPrefsStore::load(dir.path()).prefs();
        let none = CollapsedItems {
            monitors: false,
            stats: false,
            capture_status: false,
            disconnect: false,
        };
        // By the grip of the full and the collapsed bar, and by the handle bar.
        for (collapsed, collapsed_items, grip) in [
            (false, CollapsedItems::default(), "grip"),
            (true, CollapsedItems::default(), "grip"),
            (true, none, "handle"),
        ] {
            view.update_in(cx, |view, window, cx| {
                view.hud.collapsed = collapsed;
                let surface = VideoFrameSurface::from_bgra(800, 600, vec![0; 800 * 600 * 4]);
                let picture = VideoPicture {
                    display_gen: 1,
                    surface: surface.unwrap(),
                };
                view.show_picture(picture, window, cx);
            });
            let before = ToolbarPrefs {
                collapsed_items,
                ..Default::default()
            };
            set_prefs(&view, dir.path(), before, cx);
            sent(&mut receiver);
            let start = bounds(grip, cx).center();
            cx.simulate_mouse_down(start, button, Modifiers::none());
            // Along its border it follows the pointer without a jump.
            let near = start + point(px(20.), px(0.));
            for position in [start + point(px(5.), px(0.)), near] {
                cx.simulate_mouse_move(position, button, Modifiers::none());
                cx.run_until_parked();
            }
            let off = bounds(grip, cx).center() - near;
            assert!(off.x.abs() <= px(6.) && off.y == px(0.), "{off:?}");

            // Around the corner, and further than the window goes.
            for (x, y) in [(790., 200.), (790., 300.), (830., 300.)] {
                cx.simulate_mouse_move(point(px(x), px(y)), button, Modifiers::none());
                cx.run_until_parked();
            }
            let moved = bounds(grip, cx).center();
            assert!(moved.x > px(740.), "{moved:?}");
            // Nothing is saved before the release.
            assert_eq!(saved(), before);
            cx.simulate_mouse_up(point(px(830.), px(300.)), button, Modifiers::none());
            cx.run_until_parked();
            let after = saved();
            assert_eq!(after.edge, ToolbarEdge::Right);
            assert_eq!(after.collapsed_items, collapsed_items);
            assert_eq!(bounds(grip, cx).center(), moved);
            // The host's pointer stayed put, and the drag was no click.
            let sent = sent(&mut receiver);
            let keys_only = sent
                .iter()
                .all(|event| *event == InputEvent::ReleaseAllKeys);
            assert!(keys_only, "{sent:?}");
            assert_eq!(view.read_with(cx, |view, _| view.hud.collapsed), collapsed);
        }
    }

    #[gpui::test]
    fn numbered_pills_switch_monitors(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            view.hud.displays = displays(MAX_MONITOR_PILLS);
            cx.notify();
        });
        click("monitor-2", cx);
        let second = ClientCommand::SelectDisplay("id2".into());
        assert!(commands(&mut receiver).contains(&second));
        assert!(cx.debug_bounds("monitor-6").is_some());
        assert!(cx.debug_bounds("displays").is_none());

        view.update(cx, |view, cx| {
            view.hud.displays = displays(MAX_MONITOR_PILLS + 1);
            cx.notify();
        });
        click("displays", cx);
        assert!(cx.debug_bounds("monitor-1").is_none());
        assert!(cx.debug_bounds("menu").is_some());
        click("displays", cx);
        assert!(cx.debug_bounds("menu").is_none());
    }

    #[gpui::test]
    fn menus_open_beside_the_toolbar_and_close_again(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, _commands, cx) = live_view(None, cx);
        view.update(cx, |view, _| {
            view.hud.collapsed = false;
            view.hud.capabilities = Capabilities(u32::MAX);
        });
        let open = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            view.read_with(cx, |view, _| view.hud.open_menu)
        };
        for edge in [
            ToolbarEdge::Bottom,
            ToolbarEdge::Left,
            ToolbarEdge::Right,
            ToolbarEdge::Top,
        ] {
            let prefs = ToolbarPrefs {
                edge,
                ..Default::default()
            };
            set_prefs(&view, dir.path(), prefs, cx);
            for button in ["host-menu", "view-menu", "input-menu", "audio-menu"] {
                click(button, cx);
                let (bar, menu) = (bounds("toolbar", cx), bounds("menu", cx));
                let gap = match edge {
                    ToolbarEdge::Top => menu.top() - bar.bottom(),
                    ToolbarEdge::Bottom => bar.top() - menu.bottom(),
                    ToolbarEdge::Left => menu.left() - bar.right(),
                    ToolbarEdge::Right => bar.left() - menu.right(),
                };
                assert_eq!(gap, px(8.), "{edge:?}");
                // It is next to its button.
                let center = bounds(button, cx).center();
                let beside = if edge.is_vertical() {
                    menu.top() <= center.y && center.y <= menu.bottom()
                } else {
                    menu.left() <= center.x && center.x <= menu.right()
                };
                assert!(beside, "{edge:?} {button}: {menu:?} {center:?}");
                assert!(menu.left() >= px(0.) && menu.right() <= px(800.));
                assert!(menu.top() >= px(0.) && menu.bottom() <= px(600.));
            }
            // The same button closes it.
            click("audio-menu", cx);
            assert_eq!(open(cx), None);
        }
        for elsewhere in ["viewport", "files", "collapse"] {
            click("input-menu", cx);
            assert_eq!(open(cx), Some(ToolbarMenu::Input));
            if elsewhere == "viewport" {
                cx.simulate_click(point(px(20.), px(580.)), Modifiers::none());
            } else {
                click(elsewhere, cx);
            }
            assert_eq!(open(cx), None, "{elsewhere}");
        }
        // Escape closes it too, and typing goes on where it was.
        click("expand", cx);
        click("input-menu", cx);
        cx.simulate_keystrokes("escape");
        assert_eq!(open(cx), None);
        assert!(view.read_with(cx, |view, _| view.input_active));
    }

    #[gpui::test]
    fn menu_items_toggle_while_the_menu_stays_open(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        view.update(cx, |view, _| {
            view.hud.collapsed = false;
            view.hud.capabilities = Capabilities(u32::MAX);
        });
        let state = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                [
                    view.hud.capture_hotkeys,
                    view.hud.auto_game_mode,
                    view.clipboard_enabled(),
                    view.hud.show_host_cursor,
                    view.muted.load(Relaxed),
                    view.hud.host_audio_muted,
                    view.keys.swap_ctrl_cmd,
                ]
            })
        };
        assert_eq!(state(cx), [false, true, true, false, false, false, false]);
        click("input-menu", cx);
        for item in [
            "hotkeys",
            "swap-ctrl-cmd",
            "auto-game-mode",
            "clipboard",
            "host-cursor",
        ] {
            click(item, cx);
        }
        assert_eq!(state(cx), [true, false, false, true, false, false, true]);
        click("view-menu", cx);
        commands(&mut receiver);
        click("follow-Window", cx);
        let follow = ClientCommand::SetFollowMode(FollowMode::ActiveWindow);
        assert_eq!(commands(&mut receiver), [follow]);
        for (item, codec) in [
            ("codec-H.264", VideoCodec::H264),
            ("codec-HEVC", VideoCodec::Hevc),
            ("codec-Auto", VideoCodec::Hevc),
        ] {
            click(item, cx);
            let choose = ClientCommand::SetVideoCodec(codec);
            assert_eq!(commands(&mut receiver), [choose], "{item}");
        }
        for (item, pref) in [
            ("transport-TCP", MediaTransportPref::Tcp),
            ("transport-QUIC", MediaTransportPref::Quic),
            ("transport-Auto", MediaTransportPref::Auto),
        ] {
            click(item, cx);
            let choose = ClientCommand::SetMediaTransport(pref);
            assert_eq!(commands(&mut receiver), [choose], "{item}");
        }
        for (item, quality) in [
            ("quality-Sharp", StreamQuality::Sharp),
            ("quality-Native", StreamQuality::Native),
            ("quality-Balanced", StreamQuality::Balanced),
        ] {
            click(item, cx);
            let choose = ClientCommand::SetStreamQuality(quality);
            assert_eq!(commands(&mut receiver), [choose], "{item}");
        }
        click("audio-menu", cx);
        for item in ["mute", "host-mute"] {
            click(item, cx);
        }
        assert_eq!(state(cx), [true, false, false, true, true, true, true]);
        assert!(cx.debug_bounds("menu").is_some());

        // The locked pointer could not close it.
        click("input-menu", cx);
        click("game-mode", cx);
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);
        assert!(cx.debug_bounds("menu").is_none());

        // Features that the host lacks have no item.
        view.update(cx, |view, cx| {
            view.hud.game_mode = false;
            view.hud.capabilities = Capabilities::default();
            cx.notify();
        });
        assert!(cx.debug_bounds("host-menu").is_none());
        for (menu, items) in [
            ("input-menu", ["hotkeys", "game-mode", "host-cursor"]),
            ("view-menu", ["follow-Off", "quality-Balanced", "fps-60"]),
        ] {
            click(menu, cx);
            for item in items {
                assert!(cx.debug_bounds(item).is_none(), "{item}");
            }
        }
        click("codec-HEVC", cx);
        let chosen = view.read_with(cx, |view, _| view.hud.video_codec);
        assert_eq!(chosen, VideoCodecPref::Auto);
        click("transport-QUIC", cx);
        let chosen = view.read_with(cx, |view, _| view.hud.media_transport);
        assert_eq!(chosen, MediaTransportPref::Auto);
    }

    #[gpui::test]
    fn a_recording_shows_in_the_toolbar_and_is_saved_at_the_end(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        view.update(cx, |view, _| view.hud.collapsed = false);
        click("view-menu", cx);
        // There is nothing to capture yet.
        assert!(cx.debug_bounds("screenshot").is_none());
        view.update_in(cx, |view, window, cx| {
            view.show_picture(picture(1), window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("screenshot").is_some());
        assert!(cx.debug_bounds("recording").is_none());

        commands(&mut receiver);
        click("record", cx);
        assert!(commands(&mut receiver).contains(&ClientCommand::RequestKeyframe));
        let toast = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                view.toast.as_ref().map(|toast| toast.text.clone())
            })
        };
        // The pill stops it.
        click("recording", cx);
        assert!(!view.read_with(cx, |view, _| view.is_recording()));
        assert_eq!(toast(cx).as_deref(), Some("Nothing was recorded"));

        let folder = tempfile::tempdir().unwrap();
        let mut recording = Recording::new(folder.path().into());
        let keyframe = BinaryFrame::Video {
            keyframe: true,
            codec: VideoCodec::H264,
            timestamp_us: 0,
            display_gen: 1,
            data: include_bytes!("../../../iris-decode/tests/fixtures/320x180.h264")[..].into(),
        };
        recording.push(&keyframe).unwrap();
        view.update(cx, |view, cx| {
            *recorder::lock(&view.recording) = Some(recording);
            // Shows even without anything else in the collapsed toolbar.
            view.hud.collapsed = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("recording").is_some());
        view.update(cx, |view, cx| view.ended("gone".into(), cx));
        let file = std::fs::read_dir(folder.path()).unwrap().next();
        let path = file.unwrap().unwrap().path();
        let saved = format!("Saved recording: {}", path.display());
        assert_eq!(toast(cx), Some(saved));
    }

    #[gpui::test]
    fn a_click_on_the_toast_shows_the_saved_file(cx: &mut TestAppContext) {
        thread_local! {
            static SHOWN: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
        }
        let (view, mut receiver, cx) = live_view(None, cx);
        // The picture fills it.
        cx.simulate_resize(gpui::size(px(800.), px(450.)));
        let path = Path::new("a folder").join("Iris 1.png");
        view.update_in(cx, |view, window, cx| {
            view.reveal = |path| SHOWN.with_borrow_mut(|shown| shown.push(path.into()));
            view.show_picture(picture(1), window, cx);
            view.saved("screenshot", path.clone(), cx);
        });
        let clicks = |receiver: &mut _| {
            let sent = sent(receiver).into_iter();
            sent.filter(|event| matches!(event, InputEvent::MouseButton { .. }))
                .count()
        };
        click("toast", cx);
        assert_eq!(SHOWN.take(), [path]);
        assert_eq!(clicks(&mut receiver), 0);
        // The rest of the overlay still lets clicks through, and so do other toasts.
        let beside = bounds("toast", cx).bottom_left() + point(px(0.), px(40.));
        cx.simulate_click(beside, Modifiers::none());
        assert_eq!(clicks(&mut receiver), 2);
        view.update(cx, |view, cx| {
            view.show_toast("Hotkeys released".into(), cx)
        });
        click("toast", cx);
        assert_eq!(clicks(&mut receiver), 2);
        assert!(SHOWN.take().is_empty());
    }

    #[test]
    fn a_recording_that_fails_says_so_once() {
        let folder = tempfile::tempdir().unwrap();
        let recording = SharedRecording::default();
        *recorder::lock(&recording) = Some(Recording::new(folder.path().into()));
        let ClientEvent::VideoFrame(broken) = video(true, 1, b"not H.264") else {
            unreachable!()
        };
        assert!(matches!(record(&recording, &broken), Some(Err(_))));
        assert!(record(&recording, &broken).is_none());
    }

    #[gpui::test]
    fn only_users_who_insist_on_quic_hear_that_it_does_not_work(cx: &mut TestAppContext) {
        let (view, _receiver, cx) = live_view(None, cx);
        let (quic, tcp) = (MediaTransport::Quic, MediaTransport::Tcp);
        for (pref, active, expected) in [
            (MediaTransportPref::Auto, tcp, None),
            (MediaTransportPref::Quic, tcp, Some(NO_QUIC)),
            (MediaTransportPref::Quic, quic, None),
            (MediaTransportPref::Tcp, tcp, None),
        ] {
            view.update(cx, |view, cx| view.set_media_transport(pref, cx));
            client_event(&view, ClientEvent::MediaTransport(active), cx);
            let notice = view.read_with(cx, |view, _| view.notice.clone());
            assert_eq!(notice.as_deref(), expected, "{pref:?} {active:?}");
        }
    }

    #[gpui::test]
    fn the_local_cursor_hides_on_the_picture_when_the_host_shows_its_own(cx: &mut TestAppContext) {
        let (view, _commands, cx) = live_view(None, cx);
        view.update_in(cx, |view, window, cx| {
            view.show_picture(picture(1), window, cx);
        });
        cx.run_until_parked();
        let hidden_at = |x, y, cx: &mut VisualTestContext| {
            cx.simulate_mouse_move(point(px(x), px(y)), None, Modifiers::none());
            view.read_with(cx, |view, _| view.hidden_cursor.is_some())
        };
        assert!(!hidden_at(400., 300., cx));
        view.update(cx, |view, cx| view.toggle_host_cursor(cx));
        cx.run_until_parked();
        // This host can't show its cursor, so there would be none at all.
        assert!(!hidden_at(401., 300., cx));
        view.update(cx, |view, _| {
            view.hud.capabilities = Capabilities::HOST_CURSOR;
        });
        assert!(hidden_at(400., 300., cx));
        // Turned off and on from the keyboard, with the pointer at rest.
        for _ in 0..2 {
            view.update(cx, |view, cx| {
                view.toggle_host_cursor(cx);
                assert!(view.hidden_cursor.is_none());
            });
        }
        assert!(hidden_at(401., 300., cx));

        // Files dragged across the picture, perhaps to the drawer.
        let position = point(px(400.), px(300.));
        let paths = ExternalPaths::default();
        cx.simulate_event(FileDropEvent::Entered { position, paths });
        view.update_in(cx, |view, window, cx| {
            let event = MouseMoveEvent {
                position,
                ..Default::default()
            };
            view.mouse_move(&event, window, cx);
            // Before the next frame, which shows it in tests anyway.
            assert!(view.hidden_cursor.is_none());
        });
        cx.simulate_event(FileDropEvent::Submit { position });

        // Another window comes up over the pointer, which moves on across this one.
        assert!(hidden_at(400., 300., cx));
        cx.deactivate_window();
        assert!(view.read_with(cx, |view, _| view.hidden_cursor.is_none()));
        assert!(!hidden_at(401., 300., cx));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(hidden_at(400., 300., cx));

        // The bar below the picture, and the toolbar.
        assert!(!hidden_at(400., 590., cx));
        assert!(hidden_at(400., 300., cx));
        // Beside its controls: leaving one that lights up draws a frame, and in tests on Windows
        // that takes the pointer for gone.
        let toolbar = bounds("collapsed", cx).origin + point(px(2.), px(13.));
        assert!(!hidden_at(toolbar.x.into(), toolbar.y.into(), cx));
        assert!(hidden_at(400., 300., cx));
        view.update(cx, |view, cx| view.ended("gone".into(), cx));
        assert!(view.read_with(cx, |view, _| view.hidden_cursor.is_none()));
    }

    #[gpui::test]
    fn the_local_cursor_takes_the_shape_of_the_hosts_only_on_the_picture(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, _commands, cx) = capturing_view(false, false, &capture, cx);
        view.update_in(cx, |view, window, cx| {
            view.show_picture(picture(1), window, cx);
        });
        cx.run_until_parked();
        // Whether it is hidden, and whether it is one that GPUI lacks.
        let now = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                let hidden = view.hidden_cursor.is_some();
                (hidden, view.remote_cursor.is_applied())
            })
        };
        let at = |x, y, cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.simulate_mouse_move(point(px(x), px(y)), None, Modifiers::none());
            now(cx)
        };
        let shape = |shape, cx: &mut VisualTestContext| {
            client_event(&view, ClientEvent::CursorShape(shape), cx)
        };
        let custom = CursorShape::Custom {
            hash: 1,
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255; 4],
        };
        let (own, hidden, native) = ((false, false), (true, false), (false, true));

        // Not before the pointer is there.
        shape(CursorShape::Hidden, cx);
        assert_eq!(now(cx), own);
        assert_eq!(at(400., 300., cx), hidden);
        // And then also while it is at rest.
        view.update_in(cx, |view, window, cx| {
            let event = ClientEvent::CursorShape(custom);
            view.handle_update(Update::Client(event), window, cx);
            // As the next frame does, but in tests on Windows that takes the pointer for gone.
            view.sync_cursor(window);
            assert!(view.hidden_cursor.is_none() && view.remote_cursor.is_applied());
        });
        let cursor = StandardCursor::IBeam;
        shape(CursorShape::Standard { cursor }, cx);
        assert_eq!(at(401., 300., cx), own);
        let style = view.read_with(cx, |view, _| view.remote_cursor.style());
        assert_eq!(style, gpui::CursorStyle::IBeam);

        // Beside its controls: leaving one that lights up draws a frame, and in tests on Windows
        // that takes the pointer for gone.
        let toolbar = bounds("collapsed", cx).origin + point(px(2.), px(13.));
        for (look, expected) in [
            (CursorShape::Cached { hash: 1 }, native),
            (CursorShape::Hidden, hidden),
        ] {
            shape(look, cx);
            assert_eq!(at(400., 300., cx), expected);
            // The bar below the picture, and the toolbar.
            assert_eq!(at(400., 590., cx), own);
            assert_eq!(at(400., 300., cx), expected);
            assert_eq!(at(toolbar.x.into(), toolbar.y.into(), cx), own);
            assert_eq!(at(400., 300., cx), expected);

            cx.deactivate_window();
            assert_eq!(now(cx), own);
            cx.update(|window, _| window.activate_window());
            assert_eq!(at(401., 300., cx), expected);

            // The capture hides it there, so a native one stays below.
            view.update_in(cx, |view, window, cx| view.start_game_mode(window, cx));
            assert_eq!(at(400., 300., cx), (false, expected.1));
            view.update_in(cx, |view, window, cx| view.leave_game_mode(window, cx));
            assert_eq!(at(400., 300., cx), expected);

            // The host's own in the video wins.
            view.update(cx, |view, cx| {
                view.hud.capabilities = Capabilities::HOST_CURSOR;
                view.toggle_host_cursor(cx);
            });
            assert_eq!(at(401., 300., cx), hidden);
            view.update(cx, |view, cx| view.toggle_host_cursor(cx));
            assert_eq!(at(400., 300., cx), expected);
        }

        view.update(cx, |view, cx| view.ended("gone".into(), cx));
        assert_eq!(now(cx), own);
        client_event(&view, connected_again(), cx);
        // A new connection starts over.
        assert_eq!(at(400., 300., cx), own);
    }

    /// On macOS every change of the cursor shows it, although the capture has hidden it.
    #[gpui::test]
    fn game_mode_leaves_the_local_cursor_alone_until_it_ends(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, _commands, cx) = capturing_view(false, false, &capture, cx);
        view.update_in(cx, |view, window, cx| {
            view.show_picture(picture(1), window, cx);
        });
        let custom = CursorShape::Custom {
            hash: 1,
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255; 4],
        };
        client_event(&view, ClientEvent::CursorShape(custom), cx);
        cx.simulate_mouse_move(point(px(400.), px(300.)), None, Modifiers::none());
        let now = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                (view.remote_cursor.is_applied(), view.cursor_style)
            })
        };
        let native = (true, CursorStyle::Arrow);
        assert_eq!(now(cx), native);

        client_event(&view, ClientEvent::MouseGrabChanged(true), cx);
        assert_eq!(mode(&view, cx), CaptureMode::GameMode);
        assert_eq!(now(cx), native);
        let cursor = StandardCursor::IBeam;
        client_event(
            &view,
            ClientEvent::CursorShape(CursorShape::Standard { cursor }),
            cx,
        );
        view.update_in(cx, |view, _, _| view.leave_picture());
        assert_eq!(now(cx), native);

        cx.deactivate_window();
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), CaptureMode::Disabled);
        assert_eq!(now(cx), (false, CursorStyle::IBeam));
    }

    #[gpui::test]
    fn the_file_drawer_has_a_close_button(cx: &mut TestAppContext) {
        let (view, _commands, cx) = live_view(None, cx);
        view.update_in(cx, |view, window, cx| view.toggle_files(window, cx));
        cx.run_until_parked();
        // It slides in.
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.update(|window, _| window.refresh());
        click("close-files", cx);
        assert!(cx.debug_bounds("close-files").is_none());
        view.read_with(cx, |view, _| {
            // Transfers go on, and so does typing on the host.
            assert!(!view.hud.files_open && view.files.is_some() && view.input_active);
        });
    }

    #[gpui::test]
    fn the_toolbar_collapses_to_a_pill_and_back(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, _commands, cx) = capturing_view(false, false, &capture, cx);
        let shown = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            ["toolbar", "expand"].map(|selector| cx.debug_bounds(selector).is_some())
        };
        assert_eq!(shown(cx), [false, true]);
        click("expand", cx);
        assert_eq!(shown(cx), [true, false]);
        view.update_in(cx, |view, window, cx| view.start_game_mode(window, cx));
        assert_eq!(shown(cx), [false, true]);
        captured(&view, CapturedEvent::EscapeChordTriggered, cx);
        assert_eq!(shown(cx), [true, false]);
        click("collapse", cx);
        assert_eq!(shown(cx), [false, true]);
        // Typing goes on where it was.
        assert!(view.read_with(cx, |view, _| view.input_active));
    }

    /// Every control is there, at the smallest size the window can have.
    #[gpui::test]
    fn the_toolbar_fits_a_small_window(cx: &mut TestAppContext) {
        let (view, _commands, cx) = live_view(None, cx);
        cx.simulate_resize(gpui::size(px(860.), px(520.)));
        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            view.hud.capabilities = Capabilities(u32::MAX);
            view.hud.desktop_state = DesktopState::SecureUac;
            view.hud.displays = (0..3)
                .map(|number| DisplayInfo {
                    id: number.to_string(),
                    name: "Display".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_factor: 1.0,
                    is_primary: number == 0,
                })
                .collect();
            cx.notify();
        });
        cx.run_until_parked();
        let bar = cx.debug_bounds("toolbar").unwrap();
        let last = cx.debug_bounds("disconnect").unwrap();
        assert!(last.right() <= bar.right(), "{last:?} is outside {bar:?}");
        assert!(bar.left() >= px(0.) && bar.right() <= px(860.));

        // Labels come only once there is room for them and everything else.
        let narrow = bounds("view-menu", cx).size.width;
        cx.simulate_resize(gpui::size(px(LABELS_WIDTH), px(520.)));
        view.update(cx, |view, cx| {
            view.target.name = "A computer with quite a long name".into();
            view.hud.view_only = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(bounds("view-menu", cx).size.width > narrow);
        let (bar, last) = (bounds("toolbar", cx), bounds("disconnect", cx));
        assert!(last.right() <= bar.right(), "{last:?} is outside {bar:?}");
        assert!(bar.left() >= px(0.) && bar.right() <= px(LABELS_WIDTH));
    }

    #[gpui::test]
    fn fullscreen_toggles_from_the_toolbar_and_the_keyboard(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        view.update_in(cx, |view, window, cx| {
            view.hud.collapsed = false;
            view.back_to_screen(window, cx);
        });
        let fullscreen = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            view.read_with(cx, |view, _| view.fullscreen)
        };
        click("fullscreen", cx);
        assert!(fullscreen(cx));
        commands(&mut receiver);
        cx.simulate_keystrokes("ctrl-alt-shift-f");
        assert!(!fullscreen(cx));
        // The host does not get the F.
        assert_eq!(sent(&mut receiver), []);
        // Also away from the screen.
        view.update_in(cx, |view, window, cx| view.hud_focus.focus(window, cx));
        cx.simulate_keystrokes("ctrl-alt-shift-f");
        assert!(fullscreen(cx));
    }

    #[gpui::test]
    fn disconnect_closes_the_window(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            cx.notify();
        });
        drop(view);
        click("disconnect", cx);
        assert!(cx.windows().is_empty());
        assert!(commands(&mut receiver).contains(&ClientCommand::Disconnect));
    }

    /// On Windows the window still sees the clicks that the capture reports.
    #[gpui::test]
    fn the_viewport_sends_no_pointer_input_in_game_mode(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(true, false, &capture, cx);
        view.update_in(cx, |view, window, cx| {
            view.show_picture(picture(1), window, cx);
        });
        let pointer_events =
            |cx: &mut VisualTestContext, receiver: &mut mpsc::UnboundedReceiver<ClientCommand>| {
                cx.run_until_parked();
                commands(receiver);
                let position = point(px(400.), px(300.));
                cx.simulate_mouse_move(position, None, Modifiers::none());
                cx.simulate_click(position, Modifiers::none());
                cx.simulate_event(ScrollEvent {
                    position,
                    delta: ScrollDelta::Lines(point(0., 3.)),
                    ..Default::default()
                });
                commands(receiver).len()
            };
        // Move, press and release with their positions, scroll with its position.
        assert_eq!(pointer_events(cx, &mut receiver), 7);
        view.update_in(cx, |view, window, cx| view.start_game_mode(window, cx));
        assert_eq!(pointer_events(cx, &mut receiver), 0);
        captured(&view, CapturedEvent::EscapeChordTriggered, cx);
        assert_eq!(pointer_events(cx, &mut receiver), 7);
    }

    #[test]
    fn scrolling_uses_the_protocol_directions() {
        let lines = |x, y| ScrollDelta::Lines(gpui::point(x, y));
        assert_eq!(scroll_notches(lines(0.0, 3.0), false), (0.0, 1.0));
        assert_eq!(scroll_notches(lines(-3.0, 0.0), false).0, 1.0);
        #[cfg(windows)]
        assert_eq!(scroll_notches(lines(3.0, 0.0), true), (0.0, 1.0));
    }
}
