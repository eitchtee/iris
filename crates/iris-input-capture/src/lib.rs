//! Input capture for the Iris client: pointer lock, raw mouse deltas, physical keys, and
//! suppression of local OS hotkeys while a remote session has focus.
//!
//! Secure sequences that the OS never exposes (Ctrl+Alt+Del on Windows, the power button)
//! cannot be captured.

mod chord;
#[cfg(target_os = "macos")]
mod macos;
mod state;
#[cfg(target_os = "windows")]
mod windows;
mod worker;

use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use iris_proto::hid::HidUsage;
use thiserror::Error;

pub use chord::{ChordTracker, DoubleTap, EscapeChord, KeyOutcome};
#[cfg(target_os = "macos")]
pub use macos::{accessibility_permission_granted, request_accessibility_permission};

#[cfg(target_os = "macos")]
use crate::macos as platform;
#[cfg(target_os = "windows")]
use crate::windows as platform;
use state::CaptureState;
use worker::{lock, Shared, Worker};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureMode {
    #[default]
    Disabled,
    /// Captures the keyboard, OS hotkeys included. The desktop cursor works as usual.
    HotkeysOnly,
    /// Captures the keyboard, locks and hides the pointer, and reports relative motion.
    ///
    /// On Windows, clicks still reach the attached window, so the app must ignore them.
    GameMode,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CapturedEvent {
    RawMouseDelta {
        dx: i32,
        dy: i32,
    },
    /// 1 left, 2 right, 3 middle, 4 back, 5 forward.
    MouseButton {
        button: u8,
        down: bool,
    },
    /// Wheel notches; positive is right and up.
    MouseWheel {
        dx: f32,
        dy: f32,
    },
    /// A physical key. Autorepeat arrives as further `down: true` events.
    RawKey {
        hid_usage: HidUsage,
        down: bool,
    },
    /// The user pressed the escape chord. Capture is already off: the mode is now `Disabled`.
    EscapeChordTriggered,
    FocusLost,
    /// Release every key and mouse button held on the remote host.
    ReleaseAllKeys,
}

/// Native handle of the window that the pointer is locked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowHandle {
    WindowsHwnd(isize),
    MacOsNsView(usize),
    #[default]
    None,
}

#[derive(Debug, Clone, Default)]
pub struct CaptureConfig {
    pub escape_chord: EscapeChord,
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("could not start an input capture thread: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("the input capture thread is not responding")]
    WorkerNotResponding,
    #[cfg(target_os = "windows")]
    #[error("game mode needs an attached window")]
    NoWindow,
    #[cfg(target_os = "windows")]
    #[error(transparent)]
    Windows(#[from] ::windows::core::Error),
    #[cfg(target_os = "macos")]
    #[error("macOS refused the event tap; Iris needs the Accessibility permission")]
    EventTapDenied,
    #[cfg(target_os = "macos")]
    #[error("CoreGraphics error {0}")]
    CoreGraphics(i32),
}

/// Captures input while the mode is not `Disabled` and the window is focused. Dropping it
/// gives keyboard and pointer back to the OS.
///
/// If capture cannot start, the call that tried returns the error and the mode falls back to
/// `Disabled`.
pub struct InputCapture {
    shared: Shared,
    backend: Mutex<Backend>,
}

#[derive(Default)]
struct Backend {
    window: WindowHandle,
    /// Started on first use and kept until drop.
    worker: Option<Worker>,
}

impl InputCapture {
    /// `callback` runs on its own thread, so it may block or call back into `InputCapture`
    /// without delaying input. If it panics, capture ends.
    pub fn new(
        config: CaptureConfig,
        mut callback: impl FnMut(CapturedEvent) + Send + 'static,
    ) -> Result<Self, CaptureError> {
        let (sender, events) = channel();
        std::thread::Builder::new()
            .name("iris-input-events".into())
            .spawn(move || events.into_iter().for_each(&mut callback))?;
        Ok(Self {
            shared: Arc::new(Mutex::new(CaptureState::new(config.escape_chord, sender))),
            backend: Mutex::default(),
        })
    }

    pub fn set_mode(&self, mode: CaptureMode) -> Result<(), CaptureError> {
        lock(&self.shared).set_mode(mode, Instant::now());
        self.sync(&mut lock(&self.backend))
    }

    /// On Windows, call this before entering `GameMode`.
    pub fn attach_window(&self, window: WindowHandle) -> Result<(), CaptureError> {
        let mut backend = lock(&self.backend);
        backend.window = window;
        self.sync(&mut backend)
    }

    /// Capture pauses while unfocused and resumes in the same mode. Starts unfocused.
    pub fn set_focused(&self, focused: bool) -> Result<(), CaptureError> {
        lock(&self.shared).set_focused(focused, Instant::now());
        self.sync(&mut lock(&self.backend))
    }

    pub fn mode(&self) -> CaptureMode {
        lock(&self.shared).mode()
    }

    pub fn is_capturing(&self) -> bool {
        lock(&self.shared).capturing()
    }

    fn sync(&self, backend: &mut Backend) -> Result<(), CaptureError> {
        let result = self.try_sync(backend);
        if result.is_err() {
            lock(&self.shared).set_mode(CaptureMode::Disabled, Instant::now());
            let _ = self.try_sync(backend);
        }
        result
    }

    fn try_sync(&self, backend: &mut Backend) -> Result<(), CaptureError> {
        let worker = match &mut backend.worker {
            Some(worker) => worker,
            None if !self.is_capturing() => return Ok(()),
            empty => empty.insert(Worker::start(self.shared.clone())?),
        };
        worker.sync(backend.window)
    }
}

impl Drop for InputCapture {
    fn drop(&mut self) {
        // Emits ReleaseAllKeys if needed; dropping the worker then removes the hooks.
        lock(&self.shared).set_mode(CaptureMode::Disabled, Instant::now());
    }
}
