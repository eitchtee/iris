//! Connects a session's window and client to the OS input capture.

use iris_input_capture::{
    CaptureConfig, CaptureError, CaptureMode, CapturedEvent, InputCapture, WindowHandle,
};
use iris_proto::protocol::{InputEvent, MouseButton};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::sync::mpsc::UnboundedSender;

use crate::client::ClientCommand;

/// The part of [`InputCapture`] a session drives. Tests replace it, because the real one takes
/// over the keyboard and pointer of the machine they run on.
pub(crate) trait Capture {
    fn set_mode(&self, mode: CaptureMode) -> Result<(), CaptureError>;
    fn set_focused(&self, focused: bool) -> Result<(), CaptureError>;
}

impl Capture for InputCapture {
    fn set_mode(&self, mode: CaptureMode) -> Result<(), CaptureError> {
        InputCapture::set_mode(self, mode)
    }

    fn set_focused(&self, focused: bool) -> Result<(), CaptureError> {
        InputCapture::set_focused(self, focused)
    }
}

type Start = Box<dyn Fn(WindowHandle) -> Result<Box<dyn Capture>, CaptureError>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptureFailure {
    pub message: String,
    /// macOS withholds the Accessibility permission.
    pub needs_permission: bool,
}

impl From<CaptureError> for CaptureFailure {
    fn from(error: CaptureError) -> Self {
        #[cfg(target_os = "macos")]
        let needs_permission = matches!(error, CaptureError::EventTapDenied);
        #[cfg(not(target_os = "macos"))]
        let needs_permission = false;
        Self {
            message: error.to_string(),
            needs_permission,
        }
    }
}

/// Captures input for one connection. Dropping it gives keyboard and pointer back to the OS.
pub(crate) struct SessionCaptureBridge {
    start: Start,
    /// Started by the first mode that captures something.
    capture: Option<Box<dyn Capture>>,
    focused: bool,
}

impl SessionCaptureBridge {
    /// Input goes straight to `commands`. `notify` gets the escape chord and focus loss, on
    /// another thread.
    pub fn new(
        commands: UnboundedSender<ClientCommand>,
        notify: impl Fn(CapturedEvent) + Clone + Send + 'static,
    ) -> Self {
        Self::with_start(Box::new(move |window| {
            let (commands, notify) = (commands.clone(), notify.clone());
            let capture =
                InputCapture::new(
                    CaptureConfig::default(),
                    move |event| match captured_command(event) {
                        Some(command) => {
                            let _ = commands.send(command);
                        }
                        None => notify(event),
                    },
                )?;
            capture.attach_window(window)?;
            Ok(Box::new(capture))
        }))
    }

    pub fn with_start(start: Start) -> Self {
        Self {
            start,
            capture: None,
            focused: false,
        }
    }

    /// After an error nothing is captured any more.
    pub fn set_mode(
        &mut self,
        mode: CaptureMode,
        window: WindowHandle,
    ) -> Result<(), CaptureFailure> {
        let capture = match &mut self.capture {
            Some(capture) => capture,
            None if mode == CaptureMode::Disabled => return Ok(()),
            empty => {
                let capture = (self.start)(window)?;
                capture.set_focused(self.focused)?;
                empty.insert(capture)
            }
        };
        Ok(capture.set_mode(mode)?)
    }

    /// Nothing is captured while unfocused.
    pub fn set_focused(&mut self, focused: bool) -> Result<(), CaptureFailure> {
        self.focused = focused;
        if let Some(capture) = &self.capture {
            capture.set_focused(focused)?;
        }
        Ok(())
    }

    pub fn detach(&mut self) {
        self.capture = None;
    }
}

pub(crate) fn native_window(window: &gpui::Window) -> WindowHandle {
    match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => WindowHandle::WindowsHwnd(handle.hwnd.get()),
        Ok(RawWindowHandle::AppKit(handle)) => {
            WindowHandle::MacOsNsView(handle.ns_view.as_ptr() as usize)
        }
        _ => WindowHandle::None,
    }
}

/// `None` for the events that are about the capture itself.
fn captured_command(event: CapturedEvent) -> Option<ClientCommand> {
    Some(match event {
        CapturedEvent::RawMouseDelta { dx, dy } => ClientCommand::SendRawMouse { dx, dy },
        CapturedEvent::RawKey { hid_usage, down } => ClientCommand::SendRawKey { hid_usage, down },
        CapturedEvent::MouseButton { button, down } => {
            let button = match button {
                1 => MouseButton::Left,
                2 => MouseButton::Right,
                3 => MouseButton::Middle,
                4 => MouseButton::Back,
                5 => MouseButton::Forward,
                _ => return None,
            };
            ClientCommand::SendInput(InputEvent::MouseButton { button, down })
        }
        CapturedEvent::MouseWheel { dx, dy } => {
            ClientCommand::SendInput(InputEvent::MouseScroll { dx, dy })
        }
        CapturedEvent::ReleaseAllKeys => ClientCommand::SendInput(InputEvent::ReleaseAllKeys),
        CapturedEvent::EscapeChordTriggered | CapturedEvent::FocusLost => return None,
    })
}
