//! The remote screen, input forwarding and the floating toolbar.

use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, prelude::*, px, rgb, rgba, Bounds, Context, Corners, Div, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, ExternalPaths, FocusHandle, FontWeight, KeyDownEvent,
    KeyUpEvent, ModifiersChangedEvent, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    NavigationDirection, Pixels, Point, RenderImage, ScrollDelta, ScrollEvent, Stateful,
    Subscription, Task, Toggled, UTF16Selection, Window,
};
use iris_input_capture::{CaptureMode, CapturedEvent};
use iris_proto::auth::DeviceIdentity;
use iris_proto::frame::BinaryFrame;
use iris_proto::protocol::{Capabilities, InputEvent, MouseButton, VideoCodec};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};

use crate::audio::Sound;
use crate::capture_bridge::{native_window, CaptureFailure, SessionCaptureBridge};
use crate::client::{ClientCommand, ClientEvent, ConnectOptions, ConnectedHost, IrisClient};
use crate::clipboard::{self, ClipboardSync, ClipboardSyncGuard, SharedGuard};
use crate::integration::{
    DecodedFrame, DecoderFactory, FileSession, FileTransferBridge, FrameReceiver, VideoError,
};
use crate::keys::KeyForwarder;
use crate::state::{follow_mode_label, Rect, SessionHudState};
use crate::ui::{badge, banner, button, dot, muted, notice, theme, ButtonKind};
use crate::views::devices::SessionTarget;
use crate::views::files_drawer::{self, FilesDrawer};

const ESCAPE_CHORD: &str = "Ctrl+Alt+Shift+G";
/// Encoded frames waiting for the decoder before the host is slowed down.
const EVENT_BUFFER: usize = 64;
/// Between keyframe requests. The wait doubles until a picture arrives.
const KEYFRAME_WAIT: Duration = Duration::from_secs(1);
const MAX_KEYFRAME_WAIT: Duration = Duration::from_secs(30);
const TOAST_TIME: Duration = Duration::from_secs(4);
const LINES_PER_NOTCH: f32 = 3.0;
const PIXELS_PER_NOTCH: f32 = 40.0;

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

/// What every session needs from the app.
pub struct SessionEnv {
    pub runtime: Handle,
    pub identity: DeviceIdentity,
    pub device_name: String,
    pub decoder: Option<DecoderFactory>,
    pub files: Option<Box<dyn FileTransferBridge>>,
}

pub enum SessionEvent {
    Connected(ConnectedHost),
    Closed,
}

enum Phase {
    Connecting,
    AwaitingApproval { host_name: String, host_id: String },
    Live,
    Ended(String),
}

/// From the decoding and capture threads to the UI.
enum Update {
    Client(ClientEvent),
    /// Video or sound that cannot be played.
    MediaError(String),
    /// The escape chord or focus loss. Captured input goes straight to the client.
    Capture(CapturedEvent),
}

#[derive(Clone)]
struct Picture {
    image: Arc<RenderImage>,
    display_gen: u32,
}

impl Picture {
    fn new(frame: DecodedFrame) -> Result<Self, String> {
        let pixels = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)
            .ok_or("The video decoder returned a picture of the wrong size")?;
        Ok(Self {
            // GPUI reads these pixels as BGRA.
            image: Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])),
            display_gen: frame.display_gen,
        })
    }
}

pub struct SessionView {
    env: Rc<SessionEnv>,
    target: SessionTarget,
    phase: Phase,
    client: IrisClient,
    hud: SessionHudState,
    capture: SessionCaptureBridge,
    capture_failure: Option<CaptureFailure>,
    /// Says what the escape chord released, until its timer ends.
    release_toast: Option<(String, Task<()>)>,
    keys: KeyForwarder,
    /// Text an IME or dead key is still composing.
    composing: String,
    pressed: Vec<MouseButton>,
    /// Focus of the remote screen: keys go to the host only while it is set.
    screen_focus: FocusHandle,
    hud_focus: FocusHandle,
    input_active: bool,
    screen_area: Rect,
    picture: Option<Picture>,
    files: Option<Entity<FilesDrawer>>,
    file_session: Option<FileSession>,
    notice: Option<String>,
    /// Says whether syncing is on, also while there is no connection.
    clipboard_guard: SharedGuard,
    /// Set while live, if the host shares its clipboard.
    clipboard: Option<ClipboardSync>,
    /// Followed by the thread that plays the sound.
    muted: Arc<AtomicBool>,
    _updates: Task<()>,
    _pictures: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SessionEvent> for SessionView {}

struct Connection {
    client: IrisClient,
    capture: SessionCaptureBridge,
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
        let connection = connect(&env, &target, &muted, window, cx);
        Self::with_connection(env, target, muted, connection, window, cx)
    }

    fn with_connection(
        env: Rc<SessionEnv>,
        target: SessionTarget,
        muted: Arc<AtomicBool>,
        connection: Connection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let screen_focus = cx.focus_handle();
        let subscriptions = vec![
            cx.on_focus(&screen_focus, window, Self::sync_focus),
            cx.on_blur(&screen_focus, window, Self::sync_focus),
            cx.observe_window_activation(window, Self::sync_focus),
            cx.on_release(|this, cx| this.drop_picture(cx)),
        ];
        Self {
            env,
            target,
            phase: Phase::Connecting,
            client: connection.client,
            hud: SessionHudState::default(),
            capture: connection.capture,
            capture_failure: None,
            release_toast: None,
            keys: KeyForwarder::default(),
            composing: String::new(),
            pressed: Vec::new(),
            screen_focus,
            hud_focus: cx.focus_handle().tab_stop(true),
            input_active: false,
            screen_area: Rect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            },
            picture: None,
            files: None,
            file_session: None,
            notice: None,
            clipboard_guard: new_guard(true),
            clipboard: None,
            muted,
            _updates: connection.updates,
            _pictures: connection.pictures,
            _subscriptions: subscriptions,
        }
    }

    /// Whether the picture should have the whole window.
    pub fn immersive(&self) -> bool {
        self.is_live() && (self.hud.game_mode || self.hud.collapsed)
    }

    pub fn is_live(&self) -> bool {
        matches!(self.phase, Phase::Live)
    }

    pub fn target(&self) -> &SessionTarget {
        &self.target
    }

    fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let connection = connect(&self.env, &self.target, &self.muted, window, cx);
        self.client = connection.client;
        self.capture = connection.capture;
        self.capture_failure = None;
        self._updates = connection.updates;
        self._pictures = connection.pictures;
        self.phase = Phase::Connecting;
        self.hud = SessionHudState::default();
        self.notice = None;
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.stop_capture();
        self.client.send(ClientCommand::Disconnect);
        cx.emit(SessionEvent::Closed);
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
            Update::Client(event) => {
                self.hud.apply(&event);
                match event {
                    ClientEvent::AwaitingApproval { host_name, host_id } => {
                        self.phase = Phase::AwaitingApproval {
                            host_name,
                            host_id: host_id.to_string(),
                        };
                    }
                    ClientEvent::Connected(host) => self.connected(host, cx),
                    ClientEvent::ClipboardUpdate(update) => {
                        if let Some(clipboard) = &self.clipboard {
                            clipboard.apply(update);
                        }
                    }
                    ClientEvent::Disconnected(reason) => self.ended(reason, cx),
                    _ => {}
                }
            }
        }
        cx.notify();
    }

    fn connected(&mut self, host: ConnectedHost, cx: &mut Context<Self>) {
        self.phase = Phase::Live;
        self.target.name = host.name.clone();
        // A later reconnect must reach this same host.
        self.target.pinned_cert = Some(host.cert_sha256);
        self.file_session = host
            .session_token
            .clone()
            .filter(|_| host.capabilities.contains(Capabilities::FILE_TRANSFER))
            .map(|token| FileSession {
                address: self.target.address.clone(),
                cert_sha256: host.cert_sha256,
                token,
            });
        // Another connection, so nothing is in sync yet.
        self.clipboard_guard = new_guard(self.clipboard_enabled());
        self.clipboard = host
            .capabilities
            .contains(Capabilities::CLIPBOARD)
            .then(|| ClipboardSync::start(self.clipboard_guard.clone(), self.client.sender()));
        cx.emit(SessionEvent::Connected(host));
    }

    fn ended(&mut self, reason: String, cx: &mut Context<Self>) {
        self.phase = Phase::Ended(reason);
        self.stop_capture();
        self.files = None;
        self.clipboard = None;
        self.input_active = false;
        self.forget_held();
        self.drop_picture(cx);
    }

    fn drop_picture(&mut self, cx: &mut gpui::App) {
        if let Some(picture) = self.picture.take() {
            cx.drop_image(picture.image, None);
        }
    }

    fn show_picture(&mut self, picture: Picture, window: &mut Window, cx: &mut Context<Self>) {
        // The last picture can arrive after the end of the session.
        if !self.is_live() {
            return;
        }
        if let Some(old) = self.picture.replace(picture) {
            cx.drop_image(old.image, Some(window));
        }
        cx.notify();
    }

    // Input

    fn send_input(&self, event: InputEvent) {
        self.client.send(ClientCommand::SendInput(event));
    }

    fn forget_held(&mut self) {
        self.keys.reset();
        self.pressed.clear();
        self.composing.clear();
    }

    /// Runs whenever the window or the remote screen gains or loses focus.
    fn sync_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active =
            self.is_live() && window.is_window_active() && self.screen_focus.is_focused(window);
        if active == self.input_active {
            return;
        }
        self.input_active = active;
        if let Err(failure) = self.capture.set_focused(active) {
            self.capture_failed(failure);
        }
        if !active {
            self.focus_lost(window, cx);
        }
        cx.notify();
    }

    /// Ends game mode, so coming back to the window does not lock the pointer by surprise.
    fn focus_lost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hud.game_mode {
            self.hud.game_mode = false;
            self.sync_capture(window, cx);
        } else {
            self.forget_held();
            self.send_input(InputEvent::ReleaseAllKeys);
        }
    }

    /// For when the session is no longer visible. Call it after moving the focus away.
    pub fn leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_focus(window, cx);
        self.stop_capture();
        cx.notify();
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
        self.release_toast = None;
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
            let hide = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TOAST_TIME).await;
                let _ = this.update(cx, |this, cx| {
                    this.release_toast = None;
                    cx.notify();
                });
            });
            self.release_toast = Some((format!("{released} — {ESCAPE_CHORD}"), hide));
        }
        if self.hud.capture_mode() == CaptureMode::Disabled {
            self.hud_focus.focus(window, cx);
        }
    }

    fn toggle_hotkeys(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.capture_hotkeys = !self.hud.capture_hotkeys;
        self.back_to_screen(window, cx);
        self.sync_capture(window, cx);
    }

    fn start_game_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hud.enter_game_mode();
        self.files = None;
        self.back_to_screen(window, cx);
        self.sync_capture(window, cx);
    }

    /// Gives the keyboard to the remote screen, once there is one.
    pub fn back_to_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        self.screen_focus.focus(window, cx);
        self.sync_focus(window, cx);
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Tab and Enter belong to the host here, not to focus navigation.
        let modifiers = event.keystroke.modifiers;
        if modifiers.control && modifiers.alt && modifiers.shift && event.keystroke.key == "g" {
            self.release_input(window, cx);
            return cx.stop_propagation();
        }
        if self.hud.capture_mode() != CaptureMode::Disabled {
            // The capture sends physical keys. Any that also arrive here are duplicates.
            return cx.stop_propagation();
        }
        // AltGr reports modifiers although it types a character. While composing, every key
        // edits the composition.
        if event.prefer_character_input || !self.composing.is_empty() {
            return;
        }
        if let Some(input) = self.keys.key_down(&event.keystroke) {
            self.send_input(input);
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
        if self.input_active && self.hud.capture_mode() == CaptureMode::Disabled {
            for input in self.keys.modifiers_changed(event.modifiers) {
                self.send_input(input);
            }
        }
    }

    fn picture_rect(&self) -> Option<Rect> {
        let size = self.picture.as_ref()?.image.size(0);
        self.screen_area.fit(size.width.into(), size.height.into())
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
        if std::mem::take(&mut self.hud.monitor_menu_open) {
            cx.notify();
        }
        self.back_to_screen(window, cx);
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

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, _: &mut Context<Self>) {
        if !self.hud.game_mode {
            self.send_pointer(event.position);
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
        let mut guard = clipboard::lock(&self.clipboard_guard);
        guard.enabled = !guard.enabled;
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.muted.fetch_not(Relaxed);
        cx.notify();
    }

    // Rendering

    fn status(&self, cx: &mut Context<Self>) -> Option<Div> {
        let (title, detail) = match &self.phase {
            Phase::Connecting => (
                format!("Connecting to {}…", self.target.name),
                self.target.address.clone(),
            ),
            Phase::AwaitingApproval { host_name, host_id } => (
                format!("Approve this device on {host_name}"),
                format!(
                    "This device's ID is {}. The host's ID is {host_id}.",
                    self.env.identity.device_id()
                ),
            ),
            Phase::Ended(reason) => (
                format!("Not connected to {}", self.target.name),
                reason.clone(),
            ),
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
                    if ended { "Back to devices" } else { "Cancel" },
                    ButtonKind::Secondary,
                    true,
                )
                .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            );
        Some(
            div()
                .absolute()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .child(
                    div()
                        .text_size(px(18.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(title),
                )
                .child(
                    muted(detail)
                        .text_size(px(13.))
                        .max_w(px(520.))
                        .text_center(),
                )
                .when(!self.is_live(), |status| status.child(actions)),
        )
    }

    fn screen(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let view = cx.entity();
        let image = self.picture.as_ref().map(|picture| picture.image.clone());
        let surface = canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                let (focus, rect) = view.update(cx, |this, _| {
                    this.screen_area = to_rect(bounds);
                    (this.screen_focus.clone(), this.picture_rect())
                });
                window.handle_input(&focus, ElementInputHandler::new(bounds, view.clone()), cx);
                if let (Some(image), Some(rect)) = (image, rect) {
                    let target = to_bounds(rect);
                    // Fails only for a picture larger than the GPU accepts; the area stays black.
                    let _ = window.paint_image(target, target, Corners::default(), image, 0, false);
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
            .on_scroll(cx.listener(Self::scroll));
        for (button, _) in BUTTONS {
            screen = screen
                .on_mouse_down(button, cx.listener(Self::mouse_down))
                .on_mouse_up(button, cx.listener(Self::mouse_up))
                .on_mouse_up_out(button, cx.listener(Self::mouse_up));
        }
        let drawer = self.files.clone().filter(|_| self.hud.files_open);
        screen
            .when_some(
                drawer.filter(|drawer| drawer.read(cx).available()),
                |screen, drawer| {
                    screen
                        .drag_over::<ExternalPaths>(|style, _, _, _| style.opacity(0.6))
                        .on_drop(move |dropped, _, cx| {
                            drawer.update(cx, |drawer, cx| drawer.drop_files(dropped, cx));
                        })
                },
            )
            .child(surface)
    }

    fn stats(&self) -> Div {
        let mut parts = Vec::new();
        if let Some(stats) = self.hud.stats {
            parts.push(format!("{:.0} FPS", stats.fps));
            parts.push(format!("{:.1} Mbps", stats.bitrate_kbps as f32 / 1000.0));
            parts.push(
                match stats.codec {
                    VideoCodec::H264 => "H.264",
                    VideoCodec::Hevc => "HEVC",
                    VideoCodec::Av1 => "AV1",
                }
                .into(),
            );
        }
        if let Some(rtt) = self.hud.rtt_ms {
            parts.push(format!("{rtt:.0} ms"));
        }
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px_2()
            .text_size(px(12.))
            .text_color(rgb(theme::MUTED))
            .child(dot(theme::ONLINE))
            .child(if parts.is_empty() {
                self.target.name.clone()
            } else {
                parts.join("  ·  ")
            })
    }

    /// The way out of the current capture. It also shows while the toolbar has focus: a pill that
    /// came and went would move the buttons under the pointer.
    fn escape_pill(&self) -> Option<Div> {
        let text = match self.hud.capture_mode() {
            CaptureMode::GameMode => format!("🔒 Game Mode · {ESCAPE_CHORD} to release"),
            CaptureMode::HotkeysOnly => format!("⌨ Hotkeys Captured · {ESCAPE_CHORD}"),
            CaptureMode::Disabled => return None,
        };
        Some(
            badge(text)
                .rounded_full()
                .border_1()
                .border_color(rgb(theme::ACCENT))
                .text_color(rgb(theme::TEXT)),
        )
    }

    fn desktop_badge(&self) -> Option<Div> {
        let text = self.hud.secure_desktop()?;
        Some(
            badge(text)
                .debug_selector(|| "desktop-badge".into())
                .bg(rgb(theme::WARNING))
                .text_color(rgb(theme::BACKGROUND))
                .font_weight(FontWeight::SEMIBOLD),
        )
    }

    fn hud_bar(&self, cx: &mut Context<Self>) -> Div {
        let bar = div()
            .occlude()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap_1p5()
            .p_1p5()
            .rounded_lg()
            .border_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgba(0x151922F2))
            .shadow_lg();
        if self.hud.game_mode {
            // The pointer is locked, so nothing here can be clicked.
            return bar
                .child(self.stats())
                .children(self.desktop_badge())
                .children(self.escape_pill());
        }
        let toggle_bar = hud_button(
            "toggle-bar",
            if self.hud.collapsed {
                "Show controls"
            } else {
                "Hide"
            },
            ButtonKind::Secondary,
        )
        .track_focus(&self.hud_focus)
        .on_click(cx.listener(|this, _, _, cx| {
            this.hud.collapsed = !this.hud.collapsed;
            this.hud.monitor_menu_open = false;
            cx.notify();
        }));
        if self.hud.collapsed {
            return bar
                .child(self.stats())
                .children(self.desktop_badge())
                .children(self.escape_pill())
                .child(toggle_bar);
        }

        let has = |capability| self.hud.capabilities.contains(capability);
        let display = self.hud.streamed_display();
        let capturing = self.hud.capture_hotkeys;
        bar.when(!self.hud.displays.is_empty(), |bar| {
            let name = display.map_or("Display", |display| display.name.as_str());
            bar.child(
                hud_button("displays", format!("{name} ▾"), ButtonKind::Secondary).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.hud.monitor_menu_open = !this.hud.monitor_menu_open;
                        cx.notify();
                    }),
                ),
            )
        })
        .when(has(Capabilities::AUTO_FOLLOW), |bar| {
            let label = format!("Follow: {}", follow_mode_label(self.hud.follow_mode));
            bar.child(
                hud_button("follow", label, ButtonKind::Secondary).on_click(cx.listener(
                    |this, _, _, cx| {
                        let mode = this.hud.cycle_follow_mode();
                        this.client.send(ClientCommand::SetFollowMode(mode));
                        cx.notify();
                    },
                )),
            )
        })
        .when(has(Capabilities::FULL_HOTKEY_CAPTURE), |bar| {
            bar.child(
                toggle("hotkeys", "Capture hotkeys", capturing)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_hotkeys(window, cx))),
            )
        })
        .when(has(Capabilities::GAME_MODE), |bar| {
            bar.child(
                toggle("game-mode", "Game mode", false)
                    .on_click(cx.listener(|this, _, window, cx| this.start_game_mode(window, cx))),
            )
        })
        .children(self.escape_pill())
        .children(self.desktop_badge())
        .when(has(Capabilities::REMOTE_UNLOCK_SAS), |bar| {
            let kind = if self.hud.secure_desktop().is_some() {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            };
            bar.child(
                hud_button("sas", "Ctrl+Alt+Del", kind).on_click(cx.listener(
                    |this, _, window, cx| {
                        this.client.send(ClientCommand::SendSas);
                        this.back_to_screen(window, cx);
                    },
                )),
            )
        })
        .child(
            hud_button("wake", "Wake Display", ButtonKind::Secondary).on_click(cx.listener(
                |this, _, window, cx| {
                    this.client.send(ClientCommand::WakeDisplay);
                    this.back_to_screen(window, cx);
                },
            )),
        )
        .when(has(Capabilities::CLIPBOARD), |bar| {
            bar.child(
                toggle("clipboard", "Clipboard sync", self.clipboard_enabled())
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_clipboard(cx))),
            )
        })
        .child(
            if self.muted.load(Relaxed) {
                hud_button("mute", "Unmute", ButtonKind::On)
            } else {
                hud_button("mute", "Mute", ButtonKind::Secondary)
            }
            .on_click(cx.listener(|this, _, _, cx| this.toggle_mute(cx))),
        )
        .child(
            toggle("files", "Files", self.hud.files_open)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_files(cx))),
        )
        .child(self.stats())
        .child(
            hud_button("disconnect", "Disconnect", ButtonKind::Danger)
                .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
        )
        .child(toggle_bar)
    }

    fn toggle_files(&mut self, cx: &mut Context<Self>) {
        self.hud.files_open = !self.hud.files_open;
        // Kept while hidden, so transfers go on.
        if self.files.is_none() {
            let env = self.env.clone();
            let bridge = env.files.as_deref().zip(self.file_session.clone());
            let files = cx.new(|cx| FilesDrawer::new(bridge, cx));
            // Its toasts are part of this view.
            cx.observe(&files, |_, _, cx| cx.notify()).detach();
            self.files = Some(files);
        }
        cx.notify();
    }

    fn monitor_menu(&self, cx: &mut Context<Self>) -> Div {
        let streamed = self.hud.streamed_display().map(|display| &display.id);
        div()
            .occlude()
            .flex()
            .flex_col()
            .gap_1()
            .p_1p5()
            .rounded_lg()
            .border_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::SURFACE))
            .shadow_lg()
            .children(
                self.hud
                    .displays
                    .iter()
                    .enumerate()
                    .map(|(index, display)| {
                        let id = display.id.clone();
                        let label =
                            format!("{}  {}×{}", display.name, display.width, display.height);
                        let kind = if streamed == Some(&display.id) {
                            ButtonKind::On
                        } else {
                            ButtonKind::Secondary
                        };
                        button(("display", index), label, kind, true)
                            .justify_start()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.client.send(ClientCommand::SelectDisplay(id.clone()));
                                this.hud.monitor_menu_open = false;
                                this.back_to_screen(window, cx);
                                cx.notify();
                            }))
                    }),
            )
    }

    fn overlay(&self, cx: &mut Context<Self>) -> Div {
        div()
            .absolute()
            .top(px(12.))
            .left(px(12.))
            // The open drawer would cover the button that closes it.
            .right(px(if self.hud.files_open {
                12. + files_drawer::WIDTH
            } else {
                12.
            }))
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .child(self.hud_bar(cx))
            .when(self.hud.monitor_menu_open, |overlay| {
                overlay.child(self.monitor_menu(cx))
            })
            .children(
                self.release_toast
                    .as_ref()
                    .map(|(text, _)| notice(text.clone(), theme::BORDER).py_2()),
            )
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.is_live();
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(theme::BACKGROUND))
            .when(live, |view| view.child(self.screen(cx)))
            .children(self.status(cx))
            .when(live, |view| view.child(self.overlay(cx)))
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
        if !text.is_empty() && self.hud.capture_mode() == CaptureMode::Disabled {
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
    window: &mut Window,
    cx: &mut Context<SessionView>,
) -> Connection {
    let (events, received) = mpsc::channel(EVENT_BUFFER);
    let (updates, mut pending_updates) = mpsc::unbounded_channel();
    let (pictures, mut latest) = watch::channel(None);
    let options = ConnectOptions {
        address: target.address.clone(),
        identity: env.identity.clone(),
        device_name: env.device_name.clone(),
        pinned_cert: target.pinned_cert,
    };
    let decoder = env.decoder.clone();
    let client = IrisClient::connect(&env.runtime, options, events);
    let capture_updates = updates.clone();
    let capture = SessionCaptureBridge::new(client.sender(), move |event| {
        let _ = capture_updates.send(Update::Capture(event));
    });
    // Weak, because a sender would keep the session open.
    let commands = client.sender().downgrade();
    let muted = muted.clone();
    std::thread::spawn(move || {
        let mut sound = Sound::new(muted);
        let play = |packet: &[u8]| sound.play(packet);
        pump(received, decoder, play, commands, updates, pictures);
    });
    Connection {
        client,
        capture,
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

/// Decodes video in order, plays sound and passes everything else on. The UI gets only the newest picture.
fn pump(
    mut events: mpsc::Receiver<ClientEvent>,
    factory: Option<DecoderFactory>,
    mut play: impl FnMut(&[u8]) -> Result<(), String>,
    commands: mpsc::WeakUnboundedSender<ClientCommand>,
    updates: mpsc::UnboundedSender<Update>,
    pictures: watch::Sender<Option<Picture>>,
) {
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
            event => {
                if updates.send(Update::Client(event)).is_err() {
                    return;
                }
                continue;
            }
        };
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

fn decode(
    decoder: &mut Option<Box<dyn FrameReceiver>>,
    factory: &DecoderFactory,
    frame: BinaryFrame,
) -> Result<Option<Picture>, VideoError> {
    let decoder = match decoder {
        Some(decoder) => decoder,
        None => decoder.insert(factory().map_err(VideoError::Failed)?),
    };
    let picture = decoder.receive(frame)?.map(Picture::new).transpose();
    picture.map_err(VideoError::Failed)
}

fn request_capture_permission() {
    #[cfg(target_os = "macos")]
    iris_input_capture::request_accessibility_permission();
}

fn remote_button(button: gpui::MouseButton) -> Option<MouseButton> {
    let mut buttons = BUTTONS.into_iter();
    buttons
        .find(|(local, _)| *local == button)
        .map(|(_, remote)| remote)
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

/// Compact, so the whole toolbar fits one line at the default window size.
fn hud_button(
    id: &'static str,
    label: impl Into<gpui::SharedString>,
    kind: ButtonKind,
) -> Stateful<Div> {
    button(id, label, kind, true)
        .debug_selector(|| id.into())
        .h(px(28.))
        .px_2()
        .text_size(px(12.))
}

fn toggle(id: &'static str, label: &'static str, on: bool) -> Stateful<Div> {
    let kind = if on {
        ButtonKind::On
    } else {
        ButtonKind::Secondary
    };
    hud_button(id, label, kind).aria_toggled(if on { Toggled::True } else { Toggled::False })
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
    use iris_proto::protocol::DesktopState;
    use iris_proto::protocol::InputMode;

    use super::*;
    use crate::capture_bridge::Capture;
    use crate::integration::FileRequests;
    use crate::views::files_drawer::{FileTransferEvent, FileTransferRequest};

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
            client.sender().downgrade(),
            updates,
            pictures,
        );

        assert_eq!(played, [1, 2]);
        let picture = latest.borrow().clone().unwrap();
        assert_eq!(picture.display_gen, 2);
        assert_eq!(picture.image.as_bytes(0), Some(&[5, 6, 7, 8][..]));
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
        // Nothing runs on it, because the view gets a connection.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let env = Rc::new(SessionEnv {
            runtime: runtime.handle().clone(),
            identity: DeviceIdentity::generate(),
            device_name: "laptop".into(),
            decoder: None,
            files,
        });
        let (client, commands) = IrisClient::for_test();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let connection = Connection {
                client,
                capture: capture.bridge(),
                updates: Task::ready(()),
                pictures: Task::ready(()),
            };
            let target = SessionTarget {
                name: "desk".into(),
                address: "desk:7890".into(),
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
    fn the_toolbar_wakes_and_unlocks_the_host(cx: &mut TestAppContext) {
        let (view, mut receiver, cx) = live_view(None, cx);
        view.update(cx, |view, cx| {
            view.hud.collapsed = false;
            view.hud.capabilities = Capabilities::REMOTE_UNLOCK_SAS;
            cx.notify();
        });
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
        for (button, command) in [
            ("wake", ClientCommand::WakeDisplay),
            ("sas", ClientCommand::SendSas),
        ] {
            commands(&mut receiver);
            let bounds = cx.debug_bounds(button).unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            // Focus moves on the way, which releases held keys.
            assert!(commands(&mut receiver).contains(&command));
        }
    }

    struct FakeFiles(mpsc::UnboundedSender<FileTransferRequest>);

    impl FileTransferBridge for FakeFiles {
        fn open(
            &self,
            _: FileSession,
            _: mpsc::UnboundedSender<FileTransferEvent>,
        ) -> FileRequests {
            let requests = self.0.clone();
            Box::new(move |request| requests.send(request).unwrap())
        }
    }

    #[gpui::test]
    fn dropped_files_are_uploaded_while_the_drawer_is_open(cx: &mut TestAppContext) {
        let (sender, mut requests) = mpsc::unbounded_channel();
        let (view, _commands, cx) = live_view(Some(Box::new(FakeFiles(sender))), cx);
        view.update(cx, |view, _| {
            view.file_session = Some(FileSession {
                address: "desk:7890".into(),
                cert_sha256: [0; 32],
                token: "t0k".into(),
            });
        });
        let drop_at = |cx: &mut VisualTestContext, x| {
            cx.run_until_parked();
            let position = point(px(x), px(300.));
            let paths = ExternalPaths(["a.txt".into(), "b.txt".into()].into_iter().collect());
            cx.simulate_event(FileDropEvent::Entered { position, paths });
            cx.simulate_event(FileDropEvent::Submit { position });
        };
        drop_at(cx, 100.);
        assert!(requests.try_recv().is_err());

        view.update(cx, |view, cx| view.toggle_files(cx));
        // The slide-in animation follows the real clock, so the drawer may not be at x = 700 yet.
        // Whichever is there takes the files.
        for x in [100., 700.] {
            drop_at(cx, x);
        }
        let list = FileTransferRequest::List(vec![]);
        assert_eq!(requests.try_recv(), Ok(list));
        for from in ["a.txt", "b.txt", "a.txt", "b.txt"] {
            let upload = FileTransferRequest::Upload {
                from: from.into(),
                to_folder: vec![],
            };
            assert_eq!(requests.try_recv(), Ok(upload));
        }
        assert!(requests.try_recv().is_err());
    }

    /// The picture is 1600x900, so it takes 800x450 with bars of 75 above and below.
    #[gpui::test]
    fn input_reaches_the_host_only_while_the_screen_has_focus(cx: &mut TestAppContext) {
        let (view, mut commands, cx) = live_view(None, cx);
        view.update_in(cx, |view, window, cx| {
            let frame = DecodedFrame {
                width: 1600,
                height: 900,
                display_gen: 9,
                bgra: vec![0; 1600 * 900 * 4],
            };
            view.show_picture(Picture::new(frame).unwrap(), window, cx);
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
                view.release_toast.as_ref().map(|(text, _)| text.clone())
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
    fn leaving_or_ending_the_session_drops_the_capture(cx: &mut TestAppContext) {
        type End = fn(&mut SessionView, &mut Window, &mut Context<SessionView>);
        let ends: [End; 3] = [
            |view, window, cx| {
                // The app's navigation takes the focus first.
                cx.focus_handle().focus(window, cx);
                view.leave(window, cx);
            },
            |view, _, cx| view.close(cx),
            |view, _, cx| view.ended("gone".into(), cx),
        ];
        for (end, game) in ends.into_iter().flat_map(|end| [(end, false), (end, true)]) {
            let capture = FakeCapture::default();
            let (view, mut receiver, cx) = capturing_view(true, game, &capture, cx);
            view.update_in(cx, end);
            assert_eq!(mode(&view, cx), CaptureMode::Disabled);
            assert_eq!(capture.take().last(), Some(&CaptureCall::Dropped));
            let sent = commands(&mut receiver);
            for command in released(InputMode::Desktop) {
                assert!(sent.contains(&command), "{sent:?}");
            }
        }
    }

    /// On Windows the window still sees the clicks that the capture reports.
    #[gpui::test]
    fn the_viewport_sends_no_pointer_input_in_game_mode(cx: &mut TestAppContext) {
        let capture = FakeCapture::default();
        let (view, mut receiver, cx) = capturing_view(true, false, &capture, cx);
        view.update_in(cx, |view, window, cx| {
            let frame = DecodedFrame {
                width: 1600,
                height: 900,
                display_gen: 1,
                bgra: vec![0; 1600 * 900 * 4],
            };
            view.show_picture(Picture::new(frame).unwrap(), window, cx);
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
