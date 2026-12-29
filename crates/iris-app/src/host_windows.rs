//! Keeps a window open for each device that asks to connect, and one for each that is connected.

use std::time::Duration;

use gpui::{
    point, prelude::*, px, size, AnyWindowHandle, App, Bounds, Context, Entity, Pixels,
    SharedString, Size, Subscription, TitlebarOptions, WeakEntity, Window, WindowBounds, WindowId,
    WindowOptions,
};
#[cfg(windows)]
use iris_host::protected_windows::allow_moving;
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

/// How often a session's window that was never active looks for work elsewhere.
const LOOK_ELSEWHERE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostWindow {
    /// The device with this public key asks to connect.
    Pairing([u8; 32]),
    /// The session with this ID.
    Session(u64),
}

/// The user wants to see this window, also if it is minimized.
pub struct WindowRequested(pub HostWindow);

struct Entry {
    shows: HostWindow,
    /// `None` while the window is opening.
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
                let bounds = Bounds::centered(None, size(px(420.), px(300.)), cx);
                cx.open_window(
                    options("Connection request", bounds, focus),
                    move |window, cx| {
                        opened(&this, shows, focus, window, cx);
                        cx.new(|cx| {
                            keep_size(bounds.size, window, cx);
                            PairingPopup::new(host, peer, window)
                        })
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
                        window.on_window_should_close(cx, move |window, cx| {
                            // Without `HostWindows`, the app is quitting.
                            let kept = this.update(cx, |this, cx| this.keep_open(window, cx));
                            !kept.unwrap_or(false)
                        });
                        cx.new(|cx| {
                            keep_size(bounds.size, window, cx);
                            minimize_when_left(window, cx);
                            #[cfg(windows)]
                            if let WindowHandle::WindowsHwnd(hwnd) = native_window(window) {
                                allow_moving(hwnd as usize);
                            }
                            HostSessionView::new(host, id, window, cx)
                        })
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
        match entry.shows {
            // Closing the question answers it.
            HostWindow::Pairing(key) => {
                self.host.update(cx, |host, cx| host.decide(key, false, cx));
            }
            // Something got past `keep_open`, and the session goes on.
            shows @ HostWindow::Session(_) => self.open(shows, false, cx),
        }
    }

    /// Minimizes the window instead of closing it if it shows a session while any goes on: a remote
    /// user can reach the taskbar, which closes even protected windows. `false` if it may close.
    pub fn keep_open(&self, window: &Window, cx: &mut App) -> bool {
        let handle = window.window_handle();
        let mut entries = self.entries.iter();
        let shows_session = entries.any(|entry| {
            matches!(entry.shows, HostWindow::Session(_)) && entry.window == Some(handle)
        });
        let keep = shows_session && !self.host.read(cx).state().sessions.is_empty();
        if keep {
            minimize(window, cx);
        }
        keep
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

/// Gives the window this size, and again whenever something changes it.
fn keep_size<T: 'static>(size: Size<Pixels>, window: &mut Window, cx: &mut Context<T>) {
    // If the screen's resolution changed since the place was chosen, GPUI may have replaced the
    // bounds with its much larger default.
    window.resize(size);
    cx.observe_window_bounds(window, move |_, window, _| {
        let off = window.viewport_size() - size;
        // Whole pixels of the screen can't always match it exactly.
        if off.width.abs() > px(1.) || off.height.abs() > px(1.) {
            window.resize(size);
        }
    })
    .detach();
}

/// Gets the window out of the way once somebody works elsewhere, because a remote user cannot move it.
fn minimize_when_left(window: &mut Window, cx: &mut Context<HostSessionView>) {
    let mut was_active = window.is_window_active();
    cx.observe_window_activation(window, move |_, window, cx| {
        let active = window.is_window_active();
        if was_active && !active {
            minimize(window, cx);
        }
        was_active = active;
    })
    .detach();

    // It opens without the focus, and until it has had it, nothing tells when the user goes
    // elsewhere.
    cx.spawn_in(window, async move |this, cx| {
        let mut before = None;
        loop {
            cx.background_executor().timer(LOOK_ELSEWHERE).await;
            let done = this.update_in(cx, |_, window, cx| {
                if window.is_window_active() {
                    return true;
                }
                let now = frontmost();
                let left = before.is_some() && now.is_some() && now != before;
                before = before.or(now);
                if left {
                    minimize(window, cx);
                }
                left
            });
            // Fails once the window is closed.
            if done.unwrap_or(true) {
                return;
            }
        }
    })
    .detach();
}

/// What the user works in: a window on Windows, an app on macOS. `None` while that changes.
#[cfg(not(test))]
fn frontmost() -> Option<usize> {
    #[cfg(windows)]
    {
        // SAFETY: only asks for a handle.
        let window = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        (!window.is_invalid()).then_some(window.0 as usize)
    }
    #[cfg(target_os = "macos")]
    {
        let workspace = objc2_app_kit::NSWorkspace::sharedWorkspace();
        let app = workspace.frontmostApplication()?;
        Some(app.processIdentifier() as usize)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

/// Minimizes the window, but later, because the system calls GPUI back meanwhile, and GPUI is busy
/// now. Not with GPUI's `minimize_window`, which on Windows can stop a window that is minimized
/// already from ever drawing again.
#[cfg(not(test))]
fn minimize(window: &Window, cx: &App) {
    match native_window(window) {
        #[cfg(windows)]
        WindowHandle::WindowsHwnd(hwnd) => {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{IsIconic, ShowWindowAsync, SW_MINIMIZE};

            let hwnd = hwnd as usize;
            cx.spawn(async move |_| {
                let hwnd = HWND(hwnd as _);
                // SAFETY: both only fail if the window is gone.
                unsafe {
                    if !IsIconic(hwnd).as_bool() {
                        let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
                    }
                }
            })
            .detach();
        }
        #[cfg(target_os = "macos")]
        WindowHandle::MacOsNsView(view) => {
            // SAFETY: GPUI's view, which lives as long as `window`, on the main thread.
            let view = unsafe { &*(view as *const objc2_app_kit::NSView) };
            let native = view.window();
            cx.spawn(async move |_| {
                if let Some(native) = native.filter(|native| !native.isMiniaturized()) {
                    native.miniaturize(None);
                }
            })
            .detach();
        }
        _ => {}
    }
}

/// GPUI's test windows cannot be minimized, and tests must not depend on the real desktop.
#[cfg(test)]
use tests::{frontmost, minimize};

/// Deferred, because a window cannot be closed while it handles a click or opens.
fn close(window: AnyWindowHandle, cx: &mut App) {
    cx.defer(move |cx| {
        // Fails only for a window that is closing already.
        let _ = window.update(cx, |_, window, _| window.remove_window());
    });
}

fn options(title: &'static str, bounds: Bounds<Pixels>, focus: bool) -> WindowOptions {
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
fn in_corner(before: usize, cx: &App) -> Bounds<Pixels> {
    let size = size(px(340.), px(410.));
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
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use iris_host::{ActiveSessionInfo, FileAccess, SessionPermissions};
    use iris_proto::auth::DeviceIdentity;
    use tokio::sync::mpsc::UnboundedSender;

    use super::*;
    use crate::integration::HostBackendBridge;
    use crate::state::{HostEvent, PeerInfo, Store};

    thread_local! {
        static MINIMIZED: RefCell<Vec<AnyWindowHandle>> = const { RefCell::new(Vec::new()) };
        static FRONTMOST: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub(super) fn minimize(window: &Window, _: &App) {
        MINIMIZED.with_borrow_mut(|minimized| minimized.push(window.window_handle()));
    }

    pub(super) fn frontmost() -> Option<usize> {
        FRONTMOST.get()
    }

    /// The windows that were minimized since the last call.
    fn minimized() -> Vec<AnyWindowHandle> {
        MINIMIZED.take()
    }

    fn destroy(window: AnyWindowHandle, cx: &mut TestAppContext) {
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
    }

    fn activate(window: AnyWindowHandle, cx: &mut TestAppContext) {
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
    }

    #[derive(Debug, PartialEq)]
    enum Call {
        Decide([u8; 32], bool),
        Block([u8; 32], String),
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
        fn block(&self, public_key: [u8; 32], name: String) {
            self.calls.borrow_mut().push(Call::Block(public_key, name));
        }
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
                camera_monitor: false,
                remote_control: false,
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

        host.ask(5, cx);
        click(newest(cx), "block", cx);
        assert_eq!(cx.windows(), [page]);
        expected.push(Call::Decide([5; 32], false));
        expected.push(Call::Block([5; 32], "laptop".into()));
        assert_eq!(*host.calls.borrow(), expected);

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

        // A session never goes on without its window.
        destroy(first, cx);
        let mut windows = cx.windows();
        assert!(!windows.contains(&first));
        windows.retain(|window| ![page, second].contains(window));
        let [first] = windows[..] else {
            panic!("not one window again: {windows:?}");
        };
        host.connect(9, cx);
        assert_eq!(cx.windows().len(), 4);
        click(page, "manage-0", cx);
        assert_eq!(cx.windows().len(), 4);
        assert_eq!(cx.update(|cx| cx.active_window()), Some(first));
        click(first, "permission-0", cx);
        allowed.input = false;
        let last = host.calls.borrow_mut().pop();
        assert_eq!(last, Some(Call::Permit(7, allowed)));
        click(page, "manage-1", cx);
        assert_eq!(cx.windows().len(), 4);
        assert_eq!(cx.update(|cx| cx.active_window()), Some(second));

        click(second, "disconnect", cx);
        assert_eq!(*host.calls.borrow(), [Call::Disconnect(8)]);
        host.tell(HostEvent::SessionEnded(8), cx);
        assert_eq!(cx.windows().len(), 3);
        assert!(!cx.windows().contains(&second));
    }

    #[gpui::test]
    fn a_session_window_closes_only_after_the_sessions(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (page, windows) = host.open(cx);
        host.connect(7, cx);
        let monitor = newest(cx);
        assert!(!VisualTestContext::from_window(monitor, cx).simulate_close());
        assert_eq!(minimized(), [monitor]);

        // `HostWindows` closes the window at the end, and lets everybody else do so by then.
        let view = windows.read_with(cx, |windows, _| windows.host.clone());
        let events = host.events.borrow().clone().unwrap();
        let closes = Rc::new(Cell::new(None));
        let _observer = cx.update(|cx| {
            let (closes, windows) = (closes.clone(), windows.clone());
            cx.observe(&view, move |_, cx| {
                let kept = monitor.update(cx, |_, window, cx| {
                    windows.update(cx, |windows, cx| windows.keep_open(window, cx))
                });
                closes.set(kept.ok().map(|kept| !kept));
            })
        });
        let _ = events.send(HostEvent::SessionEnded(7));
        cx.run_until_parked();
        assert_eq!(closes.get(), Some(true));
        assert_eq!(cx.windows(), [page]);
        assert!(minimized().is_empty());
    }

    #[gpui::test]
    fn a_session_window_gets_out_of_the_way(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (page, _windows) = host.open(cx);
        FRONTMOST.set(Some(1));
        host.connect(7, cx);
        let monitor = newest(cx);
        activate(page, cx);
        let wait = |cx: &mut TestAppContext| {
            cx.executor().advance_clock(LOOK_ELSEWHERE);
            cx.run_until_parked();
        };
        wait(cx);
        wait(cx);
        FRONTMOST.set(None);
        wait(cx);
        assert!(minimized().is_empty());
        // It never had the focus.
        FRONTMOST.set(Some(2));
        wait(cx);
        assert_eq!(minimized(), [monitor]);

        click(page, "manage-0", cx);
        assert_eq!(cx.update(|cx| cx.active_window()), Some(monitor));
        assert!(minimized().is_empty());
        activate(page, cx);
        assert_eq!(minimized(), [monitor]);
    }

    #[gpui::test]
    fn host_windows_keep_their_size(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (_page, _windows) = host.open(cx);
        host.connect(7, cx);
        let session = (newest(cx), size(px(340.), px(410.)));
        host.ask(1, cx);
        let request = (newest(cx), size(px(420.), px(300.)));
        for (window, fixed) in [session, request] {
            let mut after = |resized| {
                cx.simulate_window_resize(window, resized);
                window
                    .update(cx, |_, window, _| window.bounds().size)
                    .unwrap()
            };
            assert_eq!(after(size(px(1536.), px(1095.))), fixed);
            assert_eq!(after(size(fixed.width, px(100.))), fixed);
            // Rounded to whole pixels, which must not be corrected forever.
            let rounded = size(fixed.width, fixed.height + px(0.4));
            assert_eq!(after(rounded), rounded);
        }
    }

    #[gpui::test]
    fn a_connection_request_stays_until_it_is_answered(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (page, windows) = host.open(cx);
        // Also while a session goes on.
        host.connect(7, cx);
        host.ask(1, cx);
        let popup = newest(cx);
        activate(popup, cx);
        activate(page, cx);
        cx.executor().advance_clock(LOOK_ELSEWHERE * 3);
        cx.run_until_parked();
        assert!(minimized().is_empty());
        let kept = windows.update(cx, |windows, cx| {
            popup.update(cx, |_, window, cx| windows.keep_open(window, cx))
        });
        assert!(!kept.unwrap());
        destroy(popup, cx);
        assert_eq!(*host.calls.borrow(), [Call::Decide([1; 32], false)]);
        assert!(!cx.windows().contains(&popup));
    }
}
