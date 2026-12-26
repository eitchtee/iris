//! Connects a session's window and client to the OS input capture.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use iris_input_capture::{
    CaptureConfig, CaptureError, CaptureMode, CapturedEvent, InputCapture, WindowHandle,
};
use iris_proto::hid::HidUsage;
use iris_proto::protocol::{InputEvent, MouseButton};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::sync::mpsc::UnboundedSender;

use crate::client::{ClientCommand, IrisClient};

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
    /// Locked until a key is sent, so none sent the old way can follow the release of all keys.
    swap_ctrl_cmd: Arc<Mutex<bool>>,
}

impl SessionCaptureBridge {
    /// Input goes straight to `commands`. `notify` gets the escape chord and focus loss, on
    /// another thread.
    pub fn new(
        commands: UnboundedSender<ClientCommand>,
        notify: impl Fn(CapturedEvent) + Clone + Send + 'static,
    ) -> Self {
        let swap_ctrl_cmd = Arc::<Mutex<bool>>::default();
        let swap = swap_ctrl_cmd.clone();
        let start: Start = Box::new(move |window| {
            let (commands, notify, swap) = (commands.clone(), notify.clone(), swap.clone());
            let capture = InputCapture::new(CaptureConfig::default(), move |event| {
                let swap = lock(&swap);
                match captured_command(event, *swap) {
                    Some(command) => {
                        let _ = commands.send(command);
                    }
                    None => notify(event),
                }
            })?;
            capture.attach_window(window)?;
            Ok(Box::new(capture))
        });
        Self {
            swap_ctrl_cmd,
            ..Self::with_start(start)
        }
    }

    pub fn with_start(start: Start) -> Self {
        Self {
            start,
            capture: None,
            focused: false,
            swap_ctrl_cmd: Arc::default(),
        }
    }

    /// Releases everything held on the host, because later releases name the other key.
    pub fn set_swap_ctrl_cmd(&self, on: bool, client: &IrisClient) {
        let mut swap = lock(&self.swap_ctrl_cmd);
        *swap = on;
        client.send(ClientCommand::SendInput(InputEvent::ReleaseAllKeys));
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

fn lock(swap: &Mutex<bool>) -> MutexGuard<'_, bool> {
    swap.lock().unwrap_or_else(PoisonError::into_inner)
}

fn swap_ctrl_and_meta(usage: HidUsage) -> HidUsage {
    match usage {
        HidUsage::LEFT_CTRL => HidUsage::LEFT_META,
        HidUsage::LEFT_META => HidUsage::LEFT_CTRL,
        HidUsage::RIGHT_CTRL => HidUsage::RIGHT_META,
        HidUsage::RIGHT_META => HidUsage::RIGHT_CTRL,
        other => other,
    }
}

/// `None` for the events that are about the capture itself. The capture has looked for the escape
/// chord by now, so the swap does not move it.
fn captured_command(event: CapturedEvent, swap_ctrl_cmd: bool) -> Option<ClientCommand> {
    Some(match event {
        CapturedEvent::RawMouseDelta { dx, dy } => ClientCommand::SendRawMouse { dx, dy },
        CapturedEvent::RawKey { hid_usage, down } => ClientCommand::SendRawKey {
            hid_usage: if swap_ctrl_cmd {
                swap_ctrl_and_meta(hid_usage)
            } else {
                hid_usage
            },
            down,
        },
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

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use iris_input_capture::{ChordTracker, EscapeChord, KeyOutcome};

    use super::*;

    fn sent(hid_usage: HidUsage, down: bool, swap: bool) -> HidUsage {
        match captured_command(CapturedEvent::RawKey { hid_usage, down }, swap) {
            Some(ClientCommand::SendRawKey {
                hid_usage,
                down: sent_down,
            }) if sent_down == down => hid_usage,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn captured_ctrl_and_meta_swap_on_their_own_side() {
        for (physical, swapped) in [
            (HidUsage::LEFT_CTRL, HidUsage::LEFT_META),
            (HidUsage::LEFT_META, HidUsage::LEFT_CTRL),
            (HidUsage::RIGHT_CTRL, HidUsage::RIGHT_META),
            (HidUsage::RIGHT_META, HidUsage::RIGHT_CTRL),
            (HidUsage::LEFT_ALT, HidUsage::LEFT_ALT),
            (HidUsage::C, HidUsage::C),
        ] {
            for down in [true, false] {
                assert_eq!(sent(physical, down, true), swapped);
                assert_eq!(sent(physical, down, false), physical);
            }
        }
    }

    #[test]
    fn the_escape_chord_stays_on_the_physical_keys() {
        let escapes = |modifier| {
            let mut tracker = ChordTracker::new(EscapeChord::default());
            for key in [modifier, HidUsage::LEFT_ALT, HidUsage::LEFT_SHIFT] {
                tracker.key(key, true, Instant::now());
                sent(key, true, true);
            }
            tracker.key(HidUsage::G, true, Instant::now()) == KeyOutcome::Escape
        };
        assert!(escapes(HidUsage::LEFT_CTRL));
        assert!(!escapes(HidUsage::LEFT_META));
        let chord = CapturedEvent::EscapeChordTriggered;
        assert_eq!(captured_command(chord, true), None);
    }

    #[test]
    fn changing_the_swap_releases_what_was_sent_the_old_way() {
        let (client, mut commands) = IrisClient::for_test();
        let bridge = SessionCaptureBridge::new(client.sender(), |_| {});
        bridge.set_swap_ctrl_cmd(true, &client);
        assert!(*lock(&bridge.swap_ctrl_cmd));
        let release = ClientCommand::SendInput(InputEvent::ReleaseAllKeys);
        assert_eq!(commands.try_recv(), Ok(release));
    }
}
