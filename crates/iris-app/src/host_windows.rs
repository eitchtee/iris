//! Keeps a window open for each device that asks to connect, and one for each that is connected.

use gpui::{
    point, prelude::*, px, size, AnyWindowHandle, App, Bounds, Context, Entity, SharedString,
    Subscription, TitlebarOptions, WeakEntity, Window, WindowBounds, WindowId, WindowOptions,
};
use iris_host::protected_windows::{
    register_protected_window, unregister_protected_window, window_id,
};
use iris_input_capture::WindowHandle;

use crate::capture_bridge::native_window;
use crate::views::host::HostView;
use crate::views::host_session::HostSessionView;
use crate::views::pairing_popup::PairingPopup;

/// Between a window and the corner of the screen, and between windows.
const GAP: f32 = 40.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostWindow {
    /// The device with this public key asks to connect.
    Pairing([u8; 32]),
    /// The session with this ID.
    Session(u64),
}

/// The user wants to see this window, also if they have closed it before.
pub struct WindowRequested(pub HostWindow);

struct Entry {
    shows: HostWindow,
    /// `None` while the window is opening, and after the user has closed it.
    window: Option<AnyWindowHandle>,
}

pub struct HostWindows {
    host: Entity<HostView>,
    entries: Vec<Entry>,
    _subscriptions: [Subscription; 3],
}

impl HostWindows {
    pub fn new(host: Entity<HostView>, cx: &mut Context<Self>) -> Self {
        Self {
            _subscriptions: [
                cx.observe(&host, |this, _, cx| this.follow_host(cx)),
                cx.subscribe(&host, |this, _, WindowRequested(shows), cx| {
                    this.show(*shows, cx);
                }),
                cx.on_window_closed({
                    let this = cx.weak_entity();
                    move |cx, closed| {
                        let _ = this.update(cx, |this, cx| this.window_closed(closed, cx));
                    }
                }),
            ],
            host,
            entries: Vec::new(),
        }
    }

    fn follow_host(&mut self, cx: &mut Context<Self>) {
        let state = self.host.read(cx).state();
        let pairing = state.pending.iter();
        let pairing = pairing.map(|peer| HostWindow::Pairing(peer.public_key));
        let sessions = state.sessions.iter();
        let sessions = sessions.map(|session| HostWindow::Session(session.session_id));
        let wanted: Vec<_> = pairing.chain(sessions).collect();

        let over = |entry: &mut Entry| !wanted.contains(&entry.shows);
        for entry in self.entries.extract_if(.., over) {
            if let Some(window) = entry.window {
                close(window, cx);
            }
        }
        for shows in wanted {
            if !self.entries.iter().any(|entry| entry.shows == shows) {
                self.entries.push(Entry {
                    shows,
                    window: None,
                });
                // Whoever works here goes on typing, and so does the remote user, whose keys must
                // not reach these windows.
                let focus = matches!(shows, HostWindow::Pairing(_));
                self.open(shows, focus, cx);
            }
        }
    }

    fn show(&mut self, shows: HostWindow, cx: &mut Context<Self>) {
        let entry = self.entries.iter().find(|entry| entry.shows == shows);
        match entry.map(|entry| entry.window) {
            Some(Some(window)) => {
                let _ = window.update(cx, |_, window, _| window.activate_window());
            }
            Some(None) => self.open(shows, true, cx),
            // It has just ended.
            None => {}
        }
    }

    fn open(&self, shows: HostWindow, focus: bool, cx: &mut Context<Self>) {
        let host = self.host.clone();
        let this = cx.weak_entity();
        match shows {
            HostWindow::Pairing(key) => {
                let mut pending = host.read(cx).state().pending.iter();
                let Some(peer) = pending.find(|peer| peer.public_key == key).cloned() else {
                    return;
                };
                let bounds = Bounds::centered(None, size(px(420.), px(260.)), cx);
                cx.open_window(
                    options("Connection request", bounds, focus),
                    move |window, cx| {
                        opened(&this, shows, focus, window, cx);
                        cx.new(|_| PairingPopup::new(host, peer, window))
                    },
                )
                .detach_and_log_err(cx);
            }
            HostWindow::Session(id) => {
                let sessions = self.entries.iter();
                let sessions = sessions.filter(|e| matches!(e.shows, HostWindow::Session(_)));
                let before = sessions.take_while(|e| e.shows != shows).count();
                let bounds = in_corner(before, cx);
                cx.open_window(
                    options("Connected device", bounds, focus),
                    move |window, cx| {
                        opened(&this, shows, focus, window, cx);
                        cx.new(|cx| HostSessionView::new(host, id, window, cx))
                    },
                )
                .detach_and_log_err(cx);
            }
        }
        if focus {
            cx.activate(true);
        }
    }

    fn window_closed(&mut self, closed: WindowId, cx: &mut Context<Self>) {
        let mut entries = self.entries.iter_mut();
        let Some(entry) =
            entries.find(|entry| entry.window.is_some_and(|w| w.window_id() == closed))
        else {
            return;
        };
        entry.window = None;
        // Closing the question answers it. A session goes on.
        if let HostWindow::Pairing(key) = entry.shows {
            self.host.update(cx, |host, cx| host.decide(key, false, cx));
        }
    }
}

fn opened(
    this: &WeakEntity<HostWindows>,
    shows: HostWindow,
    focus: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let handle = window.window_handle();
    let kept = this.update(cx, |this, _| {
        let mut entries = this.entries.iter_mut();
        let entry = entries.find(|entry| entry.shows == shows && entry.window.is_none());
        entry.map(|entry| entry.window = Some(handle)).is_some()
    });
    if !kept.unwrap_or(false) {
        // Over before it opened, or asked for twice.
        close(handle, cx);
    } else if focus {
        // Also in front of the programs of others.
        window.activate_window();
    }
}

/// Deferred, because a window cannot be closed while it handles a click or opens.
fn close(window: AnyWindowHandle, cx: &mut App) {
    cx.defer(move |cx| {
        // Fails only for a window that is closing already.
        let _ = window.update(cx, |_, window, _| window.remove_window());
    });
}

fn options(title: &'static str, bounds: Bounds<gpui::Pixels>, focus: bool) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(title)),
            ..Default::default()
        }),
        focus,
        is_resizable: false,
        ..Default::default()
    }
}

/// The lower right corner of the main screen, with room for `before` other windows to show.
fn in_corner(before: usize, cx: &App) -> Bounds<gpui::Pixels> {
    let size = size(px(340.), px(350.));
    let Some(display) = cx.primary_display() else {
        return Bounds::centered(None, size, cx);
    };
    let screen = display.visible_bounds();
    // From the corner again when the screen is full.
    let steps = (((screen.size.height - size.height) / px(GAP)) as usize).max(1);
    let offset = px(GAP * (1 + before % steps) as f32);
    let corner = screen.bottom_right();
    let origin = point(
        corner.x - size.width - offset,
        corner.y - size.height - offset,
    );
    Bounds { origin, size }
}

/// Keeps remote input away from a window for as long as its view lives. The host bridge tells the
/// service about it too.
pub struct ProtectedWindow(Option<usize>);

impl ProtectedWindow {
    pub fn new(window: &Window) -> Self {
        let handle = match native_window(window) {
            WindowHandle::WindowsHwnd(hwnd) => Some(hwnd as usize),
            #[cfg(target_os = "macos")]
            WindowHandle::MacOsNsView(view) => {
                // SAFETY: GPUI's view, which lives as long as `window`, on the main thread.
                let view = unsafe { &*(view as *const objc2_app_kit::NSView) };
                let native = view.window();
                native.map(|native| objc2::rc::Retained::as_ptr(&native) as usize)
            }
            _ => None,
        };
        let id = handle.map(window_id);
        if let Some(id) = id {
            register_protected_window(id);
        }
        Self(id)
    }
}

impl Drop for ProtectedWindow {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            unregister_protected_window(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use iris_host::{ActiveSessionInfo, FileAccess, SessionPermissions};
    use iris_proto::auth::DeviceIdentity;
    use tokio::sync::mpsc::UnboundedSender;

    use super::*;
    use crate::integration::HostBackendBridge;
    use crate::state::{HostEvent, PeerInfo, Store};

    #[derive(Debug, PartialEq)]
    enum Call {
        Decide([u8; 32], bool),
        Permit(u64, SessionPermissions),
        Disconnect(u64),
    }

    #[derive(Clone, Default)]
    struct FakeHost {
        calls: Rc<RefCell<Vec<Call>>>,
        events: Rc<RefCell<Option<UnboundedSender<HostEvent>>>>,
    }

    impl HostBackendBridge for FakeHost {
        fn file_access(&self) -> &FileAccess {
            &FileAccess::FullSystem
        }
        fn subscribe(&self, events: UnboundedSender<HostEvent>) {
            self.events.replace(Some(events));
        }
        fn start(&self, _: u16) {}
        fn stop(&self) {}
        fn decide_pairing(&self, public_key: [u8; 32], accepted: bool) {
            let call = Call::Decide(public_key, accepted);
            self.calls.borrow_mut().push(call);
        }
        fn revoke(&self, _: [u8; 32]) {}
        fn set_session_permissions(&self, id: u64, permissions: SessionPermissions) {
            let call = Call::Permit(id, permissions);
            self.calls.borrow_mut().push(call);
        }
        fn disconnect_session(&self, id: u64) {
            self.calls.borrow_mut().push(Call::Disconnect(id));
        }
        fn set_remote_unlock(&self, _: bool) {}
    }

    impl FakeHost {
        /// The host's page in the first window, and the windows that follow it.
        fn open(&self, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<HostWindows>) {
            let folder = tempfile::tempdir().unwrap();
            let store = Store::at(folder.path().into());
            let backend = Box::new(self.clone());
            let id = DeviceIdentity::generate().device_id();
            let page =
                cx.add_window(|_, cx| HostView::new(store, Some(backend), id, "desk".into(), cx));
            let host = page.root(cx).unwrap();
            (page.into(), cx.new(|cx| HostWindows::new(host, cx)))
        }

        fn tell(&self, event: HostEvent, cx: &mut TestAppContext) {
            let _ = self.events.borrow().as_ref().unwrap().send(event);
            cx.run_until_parked();
        }

        fn connect(&self, session_id: u64, cx: &mut TestAppContext) {
            let session = ActiveSessionInfo {
                session_id,
                device_id: "AAAA".into(),
                device_name: "laptop".into(),
                permissions: SessionPermissions::default(),
            };
            self.tell(HostEvent::SessionStarted(session), cx);
        }

        fn ask(&self, key: u8, cx: &mut TestAppContext) {
            let peer = PeerInfo {
                name: "laptop".into(),
                public_key: [key; 32],
            };
            self.tell(HostEvent::PairingRequested(peer), cx);
        }
    }

    fn click(window: AnyWindowHandle, selector: &'static str, cx: &mut TestAppContext) {
        cx.run_until_parked();
        let mut cx = VisualTestContext::from_window(window, cx);
        let bounds = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn newest(cx: &TestAppContext) -> AnyWindowHandle {
        let windows = cx.windows();
        *windows.iter().max_by_key(|w| w.window_id()).unwrap()
    }

    #[gpui::test]
    fn each_request_is_answered_in_its_own_window(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (page, _windows) = host.open(cx);
        let mut expected = Vec::new();
        for (key, selector) in [(1, "allow"), (2, "decline")] {
            host.ask(key, cx);
            let popup = newest(cx);
            assert_eq!(cx.update(|cx| cx.active_window()), Some(popup));
            // The same device again.
            host.ask(key, cx);
            assert_eq!(cx.windows().len(), 2);
            click(popup, selector, cx);
            assert_eq!(cx.windows(), [page]);
            expected.push(Call::Decide([key; 32], selector == "allow"));
            assert_eq!(*host.calls.borrow(), expected);
        }

        // Closed without an answer.
        host.ask(3, cx);
        let popup = newest(cx);
        popup
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        expected.push(Call::Decide([3; 32], false));
        assert_eq!(*host.calls.borrow(), expected);
        assert_eq!(cx.windows(), [page]);

        // The device gave up.
        host.ask(4, cx);
        assert_eq!(cx.windows().len(), 2);
        let public_key = [4; 32];
        host.tell(HostEvent::PairingCancelled { public_key }, cx);
        assert_eq!(cx.windows(), [page]);
        assert_eq!(*host.calls.borrow(), expected);
    }

    #[gpui::test]
    fn each_session_is_controlled_from_its_own_window(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (page, _windows) = host.open(cx);
        host.connect(7, cx);
        let first = newest(cx);
        host.connect(8, cx);
        let second = newest(cx);
        assert_eq!(cx.windows().len(), 3);

        let mut allowed = SessionPermissions::default();
        let switches: [(_, fn(&mut SessionPermissions)); 5] = [
            ("permission-0", |allowed| allowed.input = false),
            ("permission-1", |allowed| allowed.clipboard = false),
            ("permission-2", |allowed| allowed.audio = false),
            ("permission-3", |allowed| allowed.files = false),
            ("permission-0", |allowed| allowed.input = true),
        ];
        for (selector, change) in switches {
            click(first, selector, cx);
            change(&mut allowed);
            let last = host.calls.borrow_mut().pop();
            assert_eq!(last, Some(Call::Permit(7, allowed)));
        }
        assert!(host.calls.borrow().is_empty());

        // The session goes on without its window, which comes back when asked for.
        first
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        host.connect(9, cx);
        assert_eq!(cx.windows().len(), 3);
        click(page, "Manage-0", cx);
        assert_eq!(cx.windows().len(), 4);
        let first = newest(cx);
        click(first, "permission-0", cx);
        allowed.input = false;
        let last = host.calls.borrow_mut().pop();
        assert_eq!(last, Some(Call::Permit(7, allowed)));
        click(page, "Manage-1", cx);
        assert_eq!(cx.windows().len(), 4);
        assert_eq!(cx.update(|cx| cx.active_window()), Some(second));

        click(second, "disconnect", cx);
        assert_eq!(*host.calls.borrow(), [Call::Disconnect(8)]);
        host.tell(HostEvent::SessionEnded(8), cx);
        assert_eq!(cx.windows().len(), 3);
        assert!(!cx.windows().contains(&second));
    }
}
