//! The seam between the server and the machine it runs on.

use std::{
    any::Any,
    sync::{mpsc, OnceLock},
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use iris_proto::{
    frame::BinaryFrame,
    protocol::{
        CameraInfo, Capabilities, ClipboardContent, CursorShape, DesktopState, DisplayInfo,
        HostAction, InputEvent, StreamQuality,
    },
};
use iris_voxl::{
    camera::{self, CameraCapturer},
    clipboard, cursor_shape,
    display_mode::{self, DisplayModeGuard},
    encoder_trait::{hevc_encode_available, FrameFormat},
    follow::{sample_focus_displays, FocusSample},
    gamepad::{create_gamepad_injector, gamepad_available, GamepadInjector, RumbleEvent},
    host_actions::run_host_action,
    hw_encoder,
    live_audio::{self, HostSpeakerMuteGuard},
    live_capture::{Image, ScreenCapturer},
    live_input::{InputInjector, LiveInput, NativeInputInjector},
    mouse_grab::{sample_mouse_grab, GrabSample},
    privacy_screen::{privacy_screen_available, PrivacyScreenGuard},
};
use parking_lot::Mutex;
use tokio::sync::{mpsc as async_mpsc, watch};

/// Plays 48 kHz mono `i16` samples, little-endian, until it is dropped. Must not block.
pub type Microphone = Box<dyn FnMut(&[u8]) + Send>;

/// What sessions do to the host machine. Sessions share one backend.
///
/// Every method except [`open_display`](Self::open_display), [`gamepads`](Self::gamepads) and those
/// for the cameras and the host's own microphone is called from async code, so it must return
/// quickly. [`match_resolution`](Self::match_resolution) may take a second for each display, which is
/// rare enough.
pub trait HostBackend: Send + Sync {
    /// The features this backend makes work, on top of those the server provides itself.
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    /// The displays to offer, the primary one first.
    fn displays(&self) -> Result<Vec<DisplayInfo>, String> {
        iris_voxl::displays::list_displays()
    }

    /// Starts capturing a display. Runs on the thread that will use the source.
    fn open_display(&self, display: &DisplayInfo) -> Result<Box<dyn FrameSource>, String>;

    /// How many pictures a second `display` shows. `None` if this backend can't tell.
    fn refresh_rate(&self, _display: &DisplayInfo) -> Option<u32> {
        None
    }

    /// Changes `display` to the resolution that is closest to `width`x`height`. It gets its
    /// own one back once all that this returned for it is dropped. `None` if nothing had to change.
    fn match_resolution(
        &self,
        _display: &DisplayInfo,
        _width: u32,
        _height: u32,
    ) -> Result<Option<Box<dyn Any + Send>>, String> {
        Err("this host cannot change resolutions".into())
    }

    /// Which of `displays` have the cursor and the active window now.
    fn focus(&self, _displays: &[DisplayInfo]) -> FocusSample {
        FocusSample::default()
    }

    /// Whether a game holds the mouse now, going by the cursor and the active window.
    fn mouse_grab(&self, _displays: &[DisplayInfo]) -> GrabSample {
        GrabSample::default()
    }

    /// What the cursor looks like now, never as [`CursorShape::Cached`]. `None` if this backend
    /// can't tell.
    fn sample_cursor_shape(&self) -> Option<CursorShape> {
        None
    }

    /// Applies input that the session's input mode allows. `display` is the streamed one, which
    /// absolute positions (already clamped) refer to.
    fn input(&self, event: InputEvent, _display: Option<&DisplayInfo>) {
        // Not the event itself, which may be part of a password.
        log::trace!("ignored {:?}", std::mem::discriminant(&event));
    }

    fn set_clipboard(&self, _: ClipboardContent) {
        log::debug!("ignored a clipboard update");
    }

    /// Changes whenever something lands on the clipboard, also through
    /// [`set_clipboard`](Self::set_clipboard). What it holds already counts as seen.
    fn clipboard(&self) -> watch::Receiver<Option<ClipboardContent>> {
        watch::channel(None).1
    }

    /// Which desktop is showing. Sessions poll this twice a second and tell their clients.
    fn desktop_state(&self) -> DesktopState {
        DesktopState::Unknown
    }

    fn send_sas(&self) {
        log::warn!("Ctrl+Alt+Del requested, which this host cannot send yet");
    }

    fn host_action(&self, action: HostAction) {
        log::warn!("{action:?} requested, which this host cannot do");
    }

    fn wake_display(&self) {
        log::warn!("display wake requested, which this host cannot do yet");
    }

    /// Blacks out the displays there are now, but not what is captured from them, and blocks this
    /// computer's own mouse and keyboard, until the result is dropped. `on_exit` is called when
    /// someone at this computer wants it to end, and must not block.
    fn privacy_screen(
        &self,
        _on_exit: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn Send + Sync>, String> {
        Err("this host has no privacy screen".into())
    }

    /// Makes virtual gamepads for one session. May block, but `on_rumble` must not.
    fn gamepads(
        &self,
        _on_rumble: Box<dyn Fn(RumbleEvent) + Send + Sync>,
    ) -> Result<Box<dyn GamepadInjector>, String> {
        Err("this host has no virtual gamepads".into())
    }

    /// Starts capturing what the machine plays, until the receiver is dropped. It gets only
    /// [`BinaryFrame::Audio`]. `None` if this backend has no sound.
    fn audio(&self) -> Option<async_mpsc::Receiver<BinaryFrame>> {
        None
    }

    /// Opens a device that plays a client's microphone. `None` if this backend has none.
    fn microphone(&self) -> Option<Microphone> {
        None
    }

    /// The cameras of the machine.
    fn cameras(&self) -> Result<Vec<CameraInfo>, String> {
        Ok(Vec::new())
    }

    /// Turns a camera on until the result is dropped. `on_frame` gets JPEG pictures of at most `max`
    /// pixels in each direction, and must not block. It is dropped if the camera stops by itself.
    fn open_camera(
        &self,
        _id: &str,
        _max: (u32, u32),
        _on_frame: Box<dyn FnMut(Bytes) + Send>,
    ) -> Result<Box<dyn Any + Send>, String> {
        Err("this host has no cameras".into())
    }

    /// Records the machine's own microphone until the result is dropped. `on_pcm` gets 20 ms of 48 kHz
    /// mono `i16` samples at a time, little-endian, and must not block. It is dropped if the recording
    /// stops by itself.
    fn open_host_mic(
        &self,
        _on_pcm: Box<dyn FnMut(Bytes) + Send>,
    ) -> Result<Box<dyn Any + Send>, String> {
        Err("this host has no microphone".into())
    }

    /// Silences the machine's own speakers, or puts them back as they were. Always called with
    /// `false` when the last session ends.
    fn set_audio_muted(&self, _muted: bool) {}
}

/// A picture of the display. Both sides must be even.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub format: FrameFormat,
    pub width: u32,
    pub height: u32,
    pub planes: Vec<CapturedPlane>,
    pub timestamp_us: u64,
}

#[derive(Debug, Clone)]
pub struct CapturedPlane {
    pub data: Bytes,
    /// Bytes from one row to the next.
    pub stride: usize,
}

/// Stays on the thread that opened it.
pub trait FrameSource {
    /// Waits for the next frame. `None` means nothing changed for a while; return it at least
    /// every few hundred milliseconds, so that the stream can switch or stop.
    fn next_frame(&mut self) -> Result<Option<CapturedFrame>, String>;

    /// Moves on to another display, or to the same one after its geometry changed. The next frame
    /// is a whole picture of it, even if nothing on it changes.
    fn switch_display(&mut self, display: &DisplayInfo) -> Result<(), String>;

    /// Whether frames include the machine's own cursor, on this display and later ones. They don't
    /// at first.
    fn set_show_cursor(&mut self, _show: bool) {}

    /// How much of the resolution frames keep, on this display and later ones. At first it is
    /// [`StreamQuality::Balanced`]. After a change, the next frame is a whole picture, even if
    /// nothing on the display changes.
    fn set_quality(&mut self, _quality: StreamQuality) -> Result<(), String> {
        Ok(())
    }

    /// How many pictures a second are wanted at most, on this display and later ones. At first it is
    /// 60. The session takes no more than that anyway.
    fn set_target_fps(&mut self, _fps: u32) {}
}

/// Shares the real screen, clipboard, keyboard and mouse.
///
/// Sessions share what is held, so one that ends also releases the keys of the others.
pub struct LiveHostBackend {
    /// To the thread that owns the clipboard, which ends with this.
    set_clipboard: Option<mpsc::Sender<ClipboardContent>>,
    clipboard: watch::Receiver<Option<ClipboardContent>>,
    hardware: OnceLock<bool>,
    input: Option<LiveInput>,
    /// While the speakers are muted.
    speakers: Mutex<Option<HostSpeakerMuteGuard>>,
}

impl LiveHostBackend {
    pub fn new() -> Self {
        let input = NativeInputInjector::new()
            .and_then(|injector| LiveInput::spawn(injector).map_err(|e| e.to_string()));
        Self::with_input(
            input
                .inspect_err(|e| log::warn!("clients cannot control this computer: {e}"))
                .ok(),
        )
    }

    /// Sends input to `injector` instead of the machine. For tests.
    pub fn with_injector(injector: impl InputInjector + 'static) -> std::io::Result<Self> {
        Ok(Self::with_input(Some(LiveInput::spawn(injector)?)))
    }

    fn with_input(input: Option<LiveInput>) -> Self {
        let (changes, clipboard) = watch::channel(None);
        let set_clipboard = clipboard::sync(move |content| {
            changes.send_replace(Some(content));
        });
        Self {
            set_clipboard: set_clipboard
                .inspect_err(|e| log::warn!("no clipboard sharing: {e}"))
                .ok(),
            clipboard,
            hardware: OnceLock::new(),
            input,
            speakers: Mutex::default(),
        }
    }
}

impl Default for LiveHostBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl HostBackend for LiveHostBackend {
    fn capabilities(&self) -> Capabilities {
        let mut all = Capabilities::AUTO_FOLLOW
            | Capabilities::AUTO_GAME_MODE
            | Capabilities::AUDIO
            | Capabilities::HOST_AUDIO_MUTE
            | Capabilities::HOST_CURSOR;
        if self.set_clipboard.is_some() {
            all = all | Capabilities::CLIPBOARD;
        }
        if self.input.is_some() {
            all = all | Capabilities::GAME_MODE | Capabilities::FULL_HOTKEY_CAPTURE;
            if cfg!(any(windows, target_os = "macos")) {
                all = all | Capabilities::HOST_ACTIONS;
            }
        }
        if *self.hardware.get_or_init(hw_encoder::hardware_available) {
            all = all | Capabilities::HW_ENCODE;
        }
        if hevc_encode_available() {
            all = all | Capabilities::HEVC;
        }
        if cfg!(any(windows, target_os = "macos")) {
            all = all
                | Capabilities::CURSOR_SHAPE
                | Capabilities::STREAM_QUALITY
                | Capabilities::MATCH_RESOLUTION
                | Capabilities::MIC;
        }
        // Not kept, so that a cable can be installed while the host runs.
        #[cfg(any(windows, target_os = "macos"))]
        if iris_voxl::live_mic::has_virtual_device() {
            all = all | Capabilities::MIC_VIRTUAL_DEVICE;
        }
        // Not kept, so that the driver can be installed while the host runs.
        if gamepad_available() {
            all = all | Capabilities::GAMEPAD;
        }
        if privacy_screen_available() {
            all = all | Capabilities::PRIVACY_SCREEN;
        }
        #[cfg(windows)]
        if iris_voxl::win_desktop::is_running_as_system() {
            all = all | Capabilities::REMOTE_UNLOCK_SAS;
        }
        all
    }

    fn open_display(&self, display: &DisplayInfo) -> Result<Box<dyn FrameSource>, String> {
        Ok(Box::new(ScreenCapturer::new(&display.id)?))
    }

    fn refresh_rate(&self, display: &DisplayInfo) -> Option<u32> {
        display_mode::refresh_rate(&display.id)
    }

    fn match_resolution(
        &self,
        display: &DisplayInfo,
        width: u32,
        height: u32,
    ) -> Result<Option<Box<dyn Any + Send>>, String> {
        let guard = DisplayModeGuard::acquire(&display.id, width, height)?;
        Ok(guard.map(|guard| Box::new(guard) as _))
    }

    fn focus(&self, displays: &[DisplayInfo]) -> FocusSample {
        sample_focus_displays(displays)
    }

    fn mouse_grab(&self, displays: &[DisplayInfo]) -> GrabSample {
        sample_mouse_grab(displays)
    }

    fn sample_cursor_shape(&self) -> Option<CursorShape> {
        cursor_shape::sample_cursor_shape()
    }

    fn input(&self, event: InputEvent, display: Option<&DisplayInfo>) {
        if let Some(input) = &self.input {
            input.send(event, display);
        }
    }

    #[cfg(windows)]
    fn desktop_state(&self) -> DesktopState {
        iris_voxl::win_desktop::query_desktop_state()
    }

    #[cfg(windows)]
    fn send_sas(&self) {
        if let Err(e) = crate::win_service::send_sas() {
            log::warn!("cannot send Ctrl+Alt+Del: {e}");
        }
    }

    fn host_action(&self, action: HostAction) {
        let Some(input) = &self.input else { return };
        if let Err(e) = run_host_action(action, input) {
            log::warn!("{action:?} failed: {e}");
        }
    }

    fn wake_display(&self) {
        if let Some(input) = &self.input {
            input.wake_display();
        }
    }

    fn privacy_screen(
        &self,
        on_exit: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn Send + Sync>, String> {
        Ok(Box::new(PrivacyScreenGuard::acquire(on_exit)?))
    }

    fn gamepads(
        &self,
        on_rumble: Box<dyn Fn(RumbleEvent) + Send + Sync>,
    ) -> Result<Box<dyn GamepadInjector>, String> {
        create_gamepad_injector(on_rumble)
    }

    fn audio(&self) -> Option<async_mpsc::Receiver<BinaryFrame>> {
        live_audio::stream()
            .inspect_err(|e| log::warn!("no sound: {e}"))
            .ok()
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn microphone(&self) -> Option<Microphone> {
        let sink = iris_voxl::live_mic::MicSink::open()
            .inspect_err(|e| log::warn!("cannot play the client's microphone: {e}"))
            .ok()?;
        Some(Box::new(move |pcm| sink.push(pcm)))
    }

    fn cameras(&self) -> Result<Vec<CameraInfo>, String> {
        camera::list_cameras()
    }

    fn open_camera(
        &self,
        id: &str,
        max: (u32, u32),
        on_frame: Box<dyn FnMut(Bytes) + Send>,
    ) -> Result<Box<dyn Any + Send>, String> {
        Ok(Box::new(CameraCapturer::open(id, max, on_frame)?))
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn open_host_mic(
        &self,
        on_pcm: Box<dyn FnMut(Bytes) + Send>,
    ) -> Result<Box<dyn Any + Send>, String> {
        let failed = |e| log::warn!("cannot record the microphone: {e}");
        let capturer = iris_voxl::host_mic::MicCapturer::start(on_pcm, failed);
        Ok(Box::new(capturer))
    }

    fn set_audio_muted(&self, muted: bool) {
        let mut speakers = self.speakers.lock();
        if !muted {
            *speakers = None;
        } else if speakers.is_none() {
            *speakers = HostSpeakerMuteGuard::new()
                .inspect_err(|e| log::warn!("cannot mute the speakers: {e}"))
                .ok();
        }
    }

    fn set_clipboard(&self, content: ClipboardContent) {
        if let Some(sender) = &self.set_clipboard {
            let _ = sender.send(content);
        }
    }

    fn clipboard(&self) -> watch::Receiver<Option<ClipboardContent>> {
        let mut clipboard = self.clipboard.clone();
        clipboard.mark_unchanged();
        clipboard
    }
}

impl FrameSource for ScreenCapturer {
    fn next_frame(&mut self) -> Result<Option<CapturedFrame>, String> {
        let Some(frame) = ScreenCapturer::next_frame(self)? else {
            return Ok(None);
        };
        let (format, planes) = match frame.image {
            Image::Bgra { pixels, stride } => (
                FrameFormat::Bgra,
                vec![CapturedPlane {
                    data: pixels.into(),
                    stride,
                }],
            ),
            #[cfg(windows)]
            Image::Gpu(picture) => (FrameFormat::Gpu(picture), Vec::new()),
            #[cfg(target_os = "macos")]
            Image::PixelBuffer(picture) => (FrameFormat::PixelBuffer(picture), Vec::new()),
        };
        Ok(Some(CapturedFrame {
            format,
            width: frame.width,
            height: frame.height,
            planes,
            timestamp_us: frame.timestamp_us,
        }))
    }

    fn switch_display(&mut self, display: &DisplayInfo) -> Result<(), String> {
        ScreenCapturer::switch_display(self, &display.id)
    }

    fn set_show_cursor(&mut self, show: bool) {
        ScreenCapturer::set_show_cursor(self, show);
    }

    fn set_quality(&mut self, quality: StreamQuality) -> Result<(), String> {
        ScreenCapturer::set_quality(self, quality)
    }

    fn set_target_fps(&mut self, fps: u32) {
        ScreenCapturer::set_target_fps(self, fps);
    }
}

/// Lists the real displays but streams a grey picture, and leaves the machine alone. For tests.
#[derive(Debug, Default)]
pub struct StubBackend;

impl HostBackend for StubBackend {
    fn open_display(&self, display: &DisplayInfo) -> Result<Box<dyn FrameSource>, String> {
        Ok(Box::new(BlankSource::new(display.width, display.height)))
    }
}

/// A grey picture, 30 times a second.
struct BlankSource {
    frame: CapturedFrame,
    started: Instant,
}

impl BlankSource {
    fn new(width: u32, height: u32) -> Self {
        let (width, height) = ((width & !1).max(2), (height & !1).max(2));
        let (w, h) = (width as usize, height as usize);
        let plane = |stride: usize, rows: usize| CapturedPlane {
            data: vec![128; stride * rows].into(),
            stride,
        };
        Self {
            frame: CapturedFrame {
                format: FrameFormat::I420,
                width,
                height,
                planes: vec![plane(w, h), plane(w / 2, h / 2), plane(w / 2, h / 2)],
                timestamp_us: 0,
            },
            started: Instant::now(),
        }
    }
}

impl FrameSource for BlankSource {
    fn next_frame(&mut self) -> Result<Option<CapturedFrame>, String> {
        thread::sleep(Duration::from_millis(33));
        self.frame.timestamp_us = self.started.elapsed().as_micros() as u64;
        Ok(Some(self.frame.clone()))
    }

    fn switch_display(&mut self, display: &DisplayInfo) -> Result<(), String> {
        self.frame = Self::new(display.width, display.height).frame;
        Ok(())
    }
}
