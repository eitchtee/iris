//! The main window with its navigation rail, and a window for each session.

use std::rc::Rc;
use std::time::Duration;
use std::{io, mem};

use gpui::{
    actions, div, prelude::*, px, rgb, size, AnyWindowHandle, App, Bounds, Context, Div, ElementId,
    Entity, FocusHandle, FontWeight, Global, KeyBinding, Menu, MenuItem, QuitMode, Role,
    SharedString, Stateful, Subscription, TitlebarOptions, WeakEntity, Window, WindowBounds,
    WindowId, WindowOptions, WindowingRequest,
};
#[cfg(target_os = "macos")]
use iris_input_capture::WindowHandle;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use crate::autostart;
#[cfg(target_os = "macos")]
use crate::capture_bridge::native_window;
use crate::host_windows::HostWindows;
use crate::icons::{self, IrisAssets};
use crate::integration::Integrations;
use crate::state::{HostStatus, Store};
use crate::text_input;
use crate::toolbar_prefs::ToolbarPrefsStore;
use crate::tray::{self, Command, Entry, Tray};
use crate::ui::{button, dot, icon, navigate_focus, theme, window_frame, ButtonKind};
use crate::updater;
use crate::views::camera_monitor::{monitor_title, CameraMonitorView};
use crate::views::devices::{ConnectRequested, DevicesView, MonitorRequested, SessionTarget};
use crate::views::host::{status_color, HostView};
use crate::views::host_session::HostSessionView;
use crate::views::pairing_popup::PairingPopup;
use crate::views::session::{session_title, SessionEnv, SessionEvent, SessionView};
use crate::views::settings::{SettingsView, UpdateReady};

actions!(iris, [Quit, CloseWindow]);

/// How long quitting waits for the host to say goodbye to its viewers.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Keeps the app when the main window is closed, and sharing with it.
struct Running(Entity<IrisApp>);

impl Global for Running {}

/// Opens the main window, unless `minimized` or the settings leave that to the tray, and runs until
/// the user quits, which closing every window does too unless the app stays in the tray.
///
/// A host backend must use the identity from the same `store`: the UI shows its device ID.
pub fn run(store: Store, runtime: Handle, integrations: Integrations, minimized: bool) {
    let minimized = minimized || starts_minimized(&store);
    let mut application = gpui_platform::application()
        .with_assets(IrisAssets)
        .with_quit_mode(QuitMode::Explicit);
    if minimized && cfg!(target_os = "macos") {
        // Before the app runs, or its icon would flash in the Dock. Windows can open all the same.
        application = application.with_windowing(WindowingRequest::Headless);
    }
    // The program may have been moved.
    if store
        .load_config()
        .is_ok_and(|config| config.start_on_login)
        && !autostart::is_enabled()
    {
        // The settings page shows the error once the user turns it on again.
        let _ = autostart::set_enabled(true);
    }
    // On its own thread, because the previous version may still be ending.
    std::thread::spawn(updater::cleanup_old_binary);
    // A click on the Dock icon while no window is open.
    application.on_reopen(|cx| {
        let Some(Running(app)) = cx.try_global() else {
            return;
        };
        app.clone().update(cx, |app, cx| app.open_main(cx));
    });
    application.run(move |cx| {
        // macOS may end an app that has no window on the screen.
        #[cfg(target_os = "macos")]
        objc2_foundation::NSProcessInfo::processInfo().disableAutomaticTermination(
            &objc2_foundation::NSString::from_str("Iris stays in the menu bar"),
        );
        text_input::bind_keys(cx);
        bind_actions(cx);
        match IrisApp::load(store, integrations, runtime, cx) {
            Ok(app) => {
                let (commands, received) = mpsc::unbounded_channel();
                app.update(cx, |app, cx| {
                    if let Some(tray) = tray::create(commands) {
                        app.show_tray(tray, received, cx);
                    }
                    app.start(minimized, cx);
                    app.settings
                        .update(cx, |settings, cx| settings.check_on_launch(cx));
                });
                cx.set_global(Running(app));
            }
            Err(error) => {
                let error = format!("Iris cannot load this device's identity: {error}");
                cx.on_window_closed(|cx, _| cx.quit()).detach();
                cx.open_window(window_options("Iris", cx), |_, cx| {
                    cx.new(|_| Failed(error))
                })
                .detach_and_log_err(cx);
                cx.spawn(async |_| set_activation_policy(false)).detach();
                cx.activate(true);
            }
        }
    });
}

fn starts_minimized(store: &Store) -> bool {
    store
        .load_config()
        .is_ok_and(|config| config.start_minimized)
}

fn bind_actions(cx: &mut App) {
    // Deferred, because a window cannot be closed while it handles a key.
    cx.on_action(|_: &CloseWindow, cx| {
        cx.defer(|cx| {
            let Some(window) = cx.active_window() else {
                return;
            };
            let hidden = window.update(cx, |_, window, cx| match cx.try_global() {
                Some(Running(app)) => app.clone().update(cx, |app, cx| {
                    app.hide_main(window, cx) || app.keep_host_window(window, cx)
                }),
                None => false,
            });
            if !hidden.unwrap_or(false) {
                close(window, cx);
            }
        });
    });
    cx.on_action(|_: &Quit, cx| match cx.try_global() {
        Some(Running(app)) => app.clone().update(cx, |app, cx| app.quit(cx)),
        None => cx.quit(),
    });
    // While a session captures the keyboard, these never get here.
    if cfg!(target_os = "macos") {
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-w", CloseWindow, None),
        ]);
        cx.set_menus([
            Menu::new("Iris").items([MenuItem::action("Quit Iris", Quit)]),
            Menu::new("Window").items([MenuItem::action("Close Window", CloseWindow)]),
        ]);
    }
}

fn close(window: AnyWindowHandle, cx: &mut App) {
    // Fails only for a window that is closing already.
    let _ = window.update(cx, |_, window, _| window.remove_window());
}

/// Takes the window off the screen without closing it. `activate` brings it back.
fn hide(window: &Window, cx: &App) {
    let fullscreen = window.is_fullscreen();
    if fullscreen {
        // Its space would stay behind, empty, if only the window went.
        cx.hide();
    }
    #[cfg(target_os = "macos")]
    if let (false, WindowHandle::MacOsNsView(view)) = (fullscreen, native_window(window)) {
        use objc2::rc::Retained;
        use objc2_app_kit::NSView;

        // SAFETY: GPUI's view, which lives as long as `window`, on the main thread.
        let view = unsafe { Retained::retain(view as *mut NSView) };
        let native = view.and_then(|view| view.window());
        // Later, because AppKit calls GPUI back while the window goes, and GPUI is busy now.
        cx.spawn(async move |_| {
            if let Some(native) = native {
                native.orderOut(None);
            }
        })
        .detach();
    }
}

/// Takes the app out of the Dock and Cmd+Tab, or puts it back. AppKit may call GPUI back, which must
/// not be busy.
#[cfg(target_os = "macos")]
fn set_activation_policy(accessory: bool) {
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

    let Some(main_thread) = objc2::MainThreadMarker::new() else {
        return;
    };
    let policy = if accessory {
        NSApplicationActivationPolicy::Accessory
    } else {
        NSApplicationActivationPolicy::Regular
    };
    NSApplication::sharedApplication(main_thread).setActivationPolicy(policy);
}

#[cfg(not(target_os = "macos"))]
fn set_activation_policy(_: bool) {}

fn window_options(title: impl Into<SharedString>, cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(860.), px(520.))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Shown instead of the app without an identity.
struct Failed(String);

impl Render for Failed {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        window_frame().p_8().child(self.0.clone())
    }
}

/// The sidebar's.
pub(crate) const RAIL_WIDTH: f32 = 208.;

/// The root of the main window.
struct MainWindow(Entity<IrisApp>);

impl Render for MainWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        window_frame().child(self.0.clone())
    }
}

#[derive(Clone, Copy)]
enum MainState {
    Closed,
    Opening,
    Open(AnyWindowHandle),
    /// Off the screen, see `IrisApp::hide_main`.
    Hidden(AnyWindowHandle),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Devices,
    Host,
    Settings,
}

/// The root of a session's window.
struct SessionWindow(Entity<SessionView>);

impl Render for SessionWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        window_frame().child(self.0.clone())
    }
}

struct OpenSession {
    address: String,
    /// `None` while the window is opening.
    window: Option<SessionHandle>,
}

struct SessionHandle {
    window: AnyWindowHandle,
    view: WeakEntity<SessionView>,
    _subscription: Subscription,
}

/// Lives as long as the program, whether or not the main window shows it.
struct IrisApp {
    env: Rc<SessionEnv>,
    main: MainState,
    /// Whether the system has a Dock, which brings the app back even without the tray's icon.
    /// There, closing the main window only hides it.
    has_dock: bool,
    /// Whether only the tray's icon shows the app, see `IrisApp::should_be_accessory`.
    accessory: bool,
    /// Whether the app started in the tray and its main window was not opened since.
    background: bool,
    /// `None` where there is none, and while quitting.
    tray: Option<Tray>,
    /// What the tray shows.
    tray_menu: Vec<Entry>,
    quitting: bool,
    tab: Tab,
    devices: Entity<DevicesView>,
    host: Entity<HostView>,
    /// `None` while quitting.
    host_windows: Option<Entity<HostWindows>>,
    settings: Entity<SettingsView>,
    sessions: Vec<OpenSession>,
    /// The windows for cameras and microphones, by address. `None` while one is opening.
    monitors: Vec<(String, Option<AnyWindowHandle>)>,
    focus: FocusHandle,
    _subscriptions: [Subscription; 9],
}

impl IrisApp {
    /// Fails without this device's identity.
    fn load(
        store: Store,
        integrations: Integrations,
        runtime: Handle,
        cx: &mut App,
    ) -> io::Result<Entity<Self>> {
        let env = SessionEnv {
            runtime,
            identity: store.load_or_create_identity()?,
            device_name: gethostname::gethostname().to_string_lossy().into_owned(),
            decoder: integrations.decoder.clone(),
            files: None,
            store: store.clone(),
            toolbar: cx.new(|_| ToolbarPrefsStore::load(store.dir())),
        };
        Ok(cx.new(|cx| Self::new(store, env, integrations, cx)))
    }

    fn new(
        store: Store,
        mut env: SessionEnv,
        integrations: Integrations,
        cx: &mut Context<Self>,
    ) -> Self {
        let Integrations {
            host,
            discovery,
            files,
            ..
        } = integrations;
        env.files = files;
        let device_id = env.identity.device_id();
        let device_name = env.device_name.clone();
        let devices = cx.new(|cx| DevicesView::new(store.clone(), discovery, cx));
        let host = cx.new(|cx| HostView::new(store.clone(), host, device_id, device_name, cx));
        let settings =
            cx.new(|cx| SettingsView::new(store, env.toolbar.clone(), env.runtime.clone(), cx));
        Self {
            _subscriptions: [
                cx.subscribe(&devices, |this, _, ConnectRequested(target), cx| {
                    this.open_session(target.clone(), cx);
                }),
                cx.subscribe(&devices, |this, _, MonitorRequested(target), cx| {
                    this.open_monitor(target.clone(), cx);
                }),
                cx.observe(&devices, |this, _, cx| this.refresh_tray(cx)),
                // The rail and the tray show the sharing status.
                cx.observe(&host, |this, _, cx| {
                    this.refresh_tray(cx);
                    this.finish_quit(cx);
                    cx.notify();
                }),
                // The rail shows an update.
                cx.observe(&settings, |_, _, cx| cx.notify()),
                cx.subscribe(&settings, |this, _, UpdateReady(launch), cx| {
                    let launch = launch.clone();
                    // Only then are the port and the program's file free.
                    cx.on_app_quit(move |_, _| {
                        // The update is installed all the same, and nothing could show the error.
                        let _ = launch.start();
                        async {}
                    })
                    .detach();
                    this.quit(cx);
                }),
                cx.on_window_closed({
                    let app = cx.weak_entity();
                    move |cx, closed| {
                        let _ = app.update(cx, |app, cx| app.window_closed(closed, cx));
                    }
                }),
                // The windows that `HostWindows` opens.
                cx.observe_new({
                    let app = cx.weak_entity();
                    move |_: &mut PairingPopup, _, cx| {
                        let _ = app.update(cx, |app, cx| app.update_accessory(true, cx));
                    }
                }),
                cx.observe_new({
                    let app = cx.weak_entity();
                    // Whoever works here goes on typing in the program they are in.
                    move |_: &mut HostSessionView, _, cx| {
                        let _ = app.update(cx, |app, cx| app.update_accessory(false, cx));
                    }
                }),
            ],
            env: Rc::new(env),
            main: MainState::Closed,
            has_dock: cfg!(target_os = "macos"),
            accessory: false,
            background: false,
            tray: None,
            tray_menu: Vec::new(),
            quitting: false,
            tab: Tab::Devices,
            devices,
            host_windows: Some(cx.new(|cx| HostWindows::new(host.clone(), cx))),
            host,
            settings,
            sessions: Vec::new(),
            monitors: Vec::new(),
            focus: cx.focus_handle(),
        }
    }

    /// Call once, after `show_tray`. Without the tray's icon the main window opens even if
    /// `minimized`, because nothing else could open it.
    fn start(&mut self, minimized: bool, cx: &mut Context<Self>) {
        // As `run` set it, which `open_main` undoes.
        self.accessory = minimized;
        if minimized && self.tray.is_some() {
            self.background = true;
        } else {
            self.open_main(cx);
        }
    }

    /// Opens the main window, or brings it to the front.
    fn open_main(&mut self, cx: &mut Context<Self>) {
        self.background = false;
        match self.main {
            MainState::Open(window) | MainState::Hidden(window) => {
                self.main = MainState::Open(window);
                activate(window, cx);
            }
            MainState::Opening => {}
            MainState::Closed => {
                self.main = MainState::Opening;
                let app = cx.entity();
                let options = window_options("Iris", cx);
                let opening = cx.open_window(options, move |window, cx| {
                    let closing = app.downgrade();
                    window.on_window_should_close(cx, move |window, cx| {
                        let hidden = closing.update(cx, |app, cx| app.hide_main(window, cx));
                        !hidden.unwrap_or(false)
                    });
                    app.update(cx, |app, cx| {
                        app.main = MainState::Open(window.window_handle());
                        app.focus.focus(window, cx);
                    });
                    cx.new(|_| MainWindow(app))
                });
                cx.spawn(async move |this, cx| {
                    if opening.await.is_err() {
                        let _ = this.update(cx, |this, cx| {
                            this.main = MainState::Closed;
                            this.quit_if_unreachable(cx);
                        });
                    }
                })
                .detach();
            }
        }
        self.update_accessory(true, cx);
        cx.activate(true);
    }

    fn show_tray(
        &mut self,
        tray: Tray,
        mut commands: UnboundedReceiver<Command>,
        cx: &mut Context<Self>,
    ) {
        self.tray = Some(tray);
        self.refresh_tray(cx);
        cx.spawn(async move |this, cx| {
            while let Some(command) = commands.recv().await {
                if this
                    .update(cx, |this, cx| this.command(command, cx))
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
    }

    fn command(&mut self, command: Command, cx: &mut Context<Self>) {
        match command {
            Command::Open => self.open_main(cx),
            Command::Connect(address) => {
                self.devices
                    .update(cx, |devices, cx| devices.connect(&address, None, cx));
                cx.activate(true);
            }
            Command::Quit => self.quit(cx),
        }
    }

    fn refresh_tray(&mut self, cx: &App) {
        let Some(tray) = &self.tray else { return };
        let host = self.host.read(cx).state();
        let menu = tray::menu(host, self.devices.read(cx).saved());
        // The views change more often than what the menu shows of them.
        if menu != self.tray_menu {
            tray(&menu);
            self.tray_menu = menu;
        }
    }

    /// Hides the main window instead of closing it if the app stays in the tray. On macOS, users saw
    /// the app end after its last window closed, so one is always kept.
    /// `false` if `window` should close.
    fn hide_main(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        let main = window.window_handle();
        let is_main = matches!(self.main, MainState::Open(open) if open == main);
        if !self.has_dock || !is_main || self.quitting || !self.stays_in_tray(cx) {
            return false;
        }
        self.main = MainState::Hidden(main);
        hide(window, cx);
        self.update_accessory(false, cx);
        true
    }

    /// Minimizes the window of a remote user instead of closing it, see `HostWindows::keep_open`.
    fn keep_host_window(&self, window: &Window, cx: &mut Context<Self>) -> bool {
        let windows = self.host_windows.clone();
        windows
            .is_some_and(|windows| windows.update(cx, |windows, cx| windows.keep_open(window, cx)))
    }

    /// Whether to leave the Dock, where utilities such as DockDoor quit apps without a visible
    /// window. Never without the tray's icon, because then only the Dock brings the app back.
    fn should_be_accessory(&self, cx: &App) -> bool {
        self.tray.is_some()
            && self.sessions.is_empty()
            && self.monitors.is_empty()
            && match self.main {
                MainState::Hidden(main) => cx.windows() == [main],
                MainState::Closed => cx.windows().is_empty(),
                MainState::Opening | MainState::Open(_) => false,
            }
    }

    /// Call after windows come or go. `activate` brings the app to the front if it returns to the
    /// Dock, without which macOS may not show its menu bar.
    fn update_accessory(&mut self, activate: bool, cx: &mut Context<Self>) {
        let accessory = self.should_be_accessory(cx);
        // Quitting gives up the tray, which should not bring the Dock's icon back.
        if self.quitting || accessory == self.accessory {
            return;
        }
        self.accessory = accessory;
        // Later, after `hide` took the window off the screen, and while GPUI is not busy.
        cx.spawn(async move |_, cx| {
            set_activation_policy(accessory);
            if activate && !accessory {
                cx.update(|cx| cx.activate(true));
            }
        })
        .detach();
    }

    fn stays_in_tray(&self, cx: &App) -> bool {
        // Closing a pairing request must not end an app that is meant to run in the background.
        (self.tray.is_some() && self.background)
            || (self.tray.is_some() || self.has_dock) && self.settings.read(cx).close_to_tray()
    }

    /// Without a window, the tray or a Dock nothing could bring the app back. `HostWindows` opens one
    /// for each remote user, again if it was closed.
    fn quit_if_unreachable(&mut self, cx: &mut Context<Self>) {
        let hosting = !self.host.read(cx).state().sessions.is_empty();
        if cx.windows().is_empty() && !hosting && !self.stays_in_tray(cx) {
            self.quit(cx);
        }
    }

    fn quit(&mut self, cx: &mut Context<Self>) {
        if mem::replace(&mut self.quitting, true) {
            return;
        }
        self.tray = None;
        self.host_windows = None;
        // Deferred, because a window cannot be closed while it handles a key.
        cx.defer(|cx| {
            for window in cx.windows() {
                close(window, cx);
            }
        });
        self.host.read(cx).suspend();
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(STOP_TIMEOUT).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
        self.finish_quit(cx);
    }

    fn finish_quit(&self, cx: &App) {
        if self.quitting && self.host.read(cx).state().status == HostStatus::Stopped {
            cx.quit();
        }
    }

    /// Opens a window for the session, or brings the one with the same address to the front.
    fn open_session(&mut self, target: SessionTarget, cx: &mut Context<Self>) {
        let mut sessions = self.sessions.iter();
        if let Some(open) = sessions.find(|open| open.address == target.address) {
            if let Some(handle) = &open.window {
                activate(handle.window, cx);
            }
            return;
        }
        let address = target.address.clone();
        self.sessions.push(OpenSession {
            address: address.clone(),
            window: None,
        });
        self.update_accessory(true, cx);
        let app = cx.weak_entity();
        let env = self.env.clone();
        let mut options = window_options(session_title(&target.name), cx);
        if env.store.load_host_prefs(&address).fullscreen {
            let windowed = options.window_bounds.unwrap_or_default().get_bounds();
            options.window_bounds = Some(WindowBounds::Fullscreen(windowed));
        }
        let opening = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| SessionView::new(env, target, window, cx));
            let handle = window.window_handle();
            // Fails only while the app ends.
            let _ = app.update(cx, |app, cx| app.session_opened(&view, handle, cx));
            cx.new(|_| SessionWindow(view))
        });
        cx.spawn(async move |this, cx| {
            let Err(error) = opening.await else { return };
            let _ = this.update(cx, |this, cx| {
                this.sessions.retain(|open| open.address != address);
                this.update_accessory(false, cx);
                this.devices.update(cx, |devices, cx| {
                    devices.fail(format!("Could not open a window: {error}"), cx);
                });
            });
        })
        .detach();
    }

    /// As [`Self::open_session`], for the host's cameras and microphone.
    fn open_monitor(&mut self, target: SessionTarget, cx: &mut Context<Self>) {
        let mut monitors = self.monitors.iter();
        if let Some((_, window)) = monitors.find(|(address, _)| *address == target.address) {
            if let Some(window) = *window {
                activate(window, cx);
            }
            return;
        }
        let address = target.address.clone();
        self.monitors.push((address.clone(), None));
        self.update_accessory(true, cx);
        let env = self.env.clone();
        let options = window_options(monitor_title(&target.name), cx);
        let opening = cx.open_window(options, move |window, cx| {
            cx.new(|cx| CameraMonitorView::new(env, target, window, cx))
        });
        cx.spawn(async move |this, cx| {
            let opened = opening.await;
            let _ = this.update(cx, |this, cx| match opened {
                Ok(window) => {
                    let mut monitors = this.monitors.iter_mut();
                    if let Some((_, open)) = monitors.find(|(opened, _)| *opened == address) {
                        *open = Some(window.into());
                    }
                }
                Err(error) => {
                    this.monitors.retain(|(opened, _)| *opened != address);
                    this.update_accessory(false, cx);
                    this.devices.update(cx, |devices, cx| {
                        devices.fail(format!("Could not open a window: {error}"), cx);
                    });
                }
            });
        })
        .detach();
    }

    fn session_opened(
        &mut self,
        view: &Entity<SessionView>,
        window: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        let address = &view.read(cx).target().address;
        let mut sessions = self.sessions.iter_mut();
        let Some(open) = sessions.find(|open| open.address == *address) else {
            return;
        };
        open.window = Some(SessionHandle {
            window,
            view: view.downgrade(),
            _subscription: cx.subscribe(view, Self::session_event),
        });
        cx.notify();
    }

    fn window_closed(&mut self, closed: WindowId, cx: &mut Context<Self>) {
        self.sessions.retain(|open| {
            let window = open.window.as_ref().map(|handle| handle.window.window_id());
            window != Some(closed)
        });
        self.monitors
            .retain(|(_, window)| window.is_none_or(|window| window.window_id() != closed));
        if matches!(self.main, MainState::Open(window) | MainState::Hidden(window) if window.window_id() == closed)
        {
            self.main = MainState::Closed;
        }
        self.quit_if_unreachable(cx);
        self.update_accessory(false, cx);
        cx.notify();
    }

    fn session_event(
        &mut self,
        session: Entity<SessionView>,
        event: &SessionEvent,
        cx: &mut Context<Self>,
    ) {
        if let SessionEvent::Connected(host) = event {
            let address = session.read(cx).target().address.clone();
            self.devices.update(cx, |devices, cx| {
                devices.remember(address, host, cx);
            });
        }
        // The rail shows names and which sessions are live.
        cx.notify();
    }

    fn show(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn rail(&self, cx: &mut Context<Self>) -> Div {
        div()
            .w(px(RAIL_WIDTH))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .bg(rgb(theme::SURFACE))
            .border_r_1()
            .border_color(rgb(theme::BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .pt_1()
                    .pb_4()
                    .child(
                        div()
                            .size(px(18.))
                            .rounded_full()
                            .border_4()
                            .border_color(rgb(theme::ACCENT)),
                    )
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Iris"),
                    ),
            )
            .child(self.tab("tab-devices", icons::MONITOR, "Devices", Tab::Devices, cx))
            .child(self.tab("tab-host", icons::SHARE, "Share", Tab::Host, cx))
            .child(self.tab(
                "tab-settings",
                icons::SETTINGS,
                "Settings",
                Tab::Settings,
                cx,
            ))
            .children(self.open_sessions(cx))
            .child(div().flex_1())
            .children(self.update_card(cx))
            .child(self.host_pill(cx))
    }

    fn tab(
        &self,
        id: &'static str,
        path: &'static str,
        label: &'static str,
        tab: Tab,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = self.tab == tab;
        let color = if selected {
            theme::ACCENT_BRIGHT
        } else {
            theme::MUTED
        };
        rail_item(id, label)
            .debug_selector(|| id.into())
            .role(Role::Tab)
            .aria_selected(selected)
            .when(selected, |item| {
                item.bg(rgb(theme::RAISED)).text_color(rgb(theme::TEXT))
            })
            .child(icon(path, 16., color))
            .child(label)
            .on_click(cx.listener(move |this, _, window, cx| this.show(tab, window, cx)))
    }

    fn open_sessions(&self, cx: &App) -> Option<Div> {
        let handles = self.sessions.iter().filter_map(|open| open.window.as_ref());
        let items: Vec<_> = handles
            .filter_map(|handle| Some((handle.window, handle.view.upgrade()?)))
            .enumerate()
            .map(|(index, (window, view))| {
                let session = view.read(cx);
                let name = session.target().name.clone();
                rail_item(("open-session", index), name.clone())
                    .role(Role::Button)
                    .aria_description(session.target().address.clone())
                    .debug_selector(|| format!("open-session-{index}"))
                    .child(dot(if session.is_live() {
                        theme::ONLINE
                    } else {
                        theme::FAINT
                    }))
                    .child(div().min_w_0().truncate().child(name))
                    .on_click(move |_, _, cx| activate(window, cx))
            })
            .collect();
        (!items.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .mt_3()
                .pt_3()
                .border_t_1()
                .border_color(rgb(theme::BORDER))
                .children(items)
        })
    }

    fn update_card(&self, cx: &mut Context<Self>) -> Option<Div> {
        let version = self.settings.read(cx).update()?.version();
        Some(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap_2()
                .mb_1()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(rgb(0x3D3470))
                .bg(rgb(0x1B1833))
                .text_size(px(13.))
                .child(format!("Update v{version} available"))
                .child(
                    button("update", "Update", ButtonKind::Primary, true)
                        .debug_selector(|| "update".into())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.show(Tab::Settings, window, cx)),
                        ),
                ),
        )
    }

    fn host_pill(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let state = self.host.read(cx).state();
        let (color, text) = match state.pending.len() {
            0 => (status_color(state), state.status_label()),
            1 => (theme::WARNING, "1 pairing request".into()),
            count => (theme::WARNING, format!("{count} pairing requests")),
        };
        rail_item("host-status", text.clone())
            .role(Role::Button)
            .border_color(rgb(theme::BORDER))
            .text_size(px(13.))
            .child(dot(color))
            .child(text)
            .on_click(cx.listener(|this, _, window, cx| this.show(Tab::Host, window, cx)))
    }
}

fn activate(window: AnyWindowHandle, cx: &mut App) {
    // Fails only for a window that is closing, which leaves nothing to show.
    let _ = window.update(cx, |_, window, _| window.activate_window());
}

fn rail_item(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .aria_label(label)
        .tab_index(0)
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .h(px(38.))
        .px_3()
        .rounded_md()
        .border_1()
        .border_color(rgb(theme::SURFACE))
        .cursor_pointer()
        .text_color(rgb(theme::MUTED))
        .hover(|style| style.bg(rgb(theme::RAISED)))
        .focus_visible(|style| style.border_color(rgb(theme::ACCENT)))
}

impl Render for IrisApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.tab {
            Tab::Devices => self.devices.clone().into_any_element(),
            Tab::Host => self.host.clone().into_any_element(),
            Tab::Settings => self.settings.clone().into_any_element(),
        };
        div()
            .id("app")
            .track_focus(&self.focus)
            .on_key_down(navigate_focus)
            .size_full()
            .flex()
            .child(self.rail(cx))
            .child(div().flex_1().h_full().min_w_0().child(content))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use iris_host::{ActiveSessionInfo, FileAccess, SessionPermissions};
    use tokio::sync::mpsc::UnboundedSender;

    use super::*;
    use crate::integration::HostBackendBridge;
    use crate::state::{
        AppConfig, HostEvent, HostSessionPrefs, PeerInfo, SavedDevice, ServiceState,
    };
    use crate::toolbar_prefs::ToolbarEdge;

    fn open_app(
        store: Store,
        integrations: Integrations,
        runtime: Handle,
        cx: &mut TestAppContext,
    ) -> (Entity<IrisApp>, AnyWindowHandle) {
        let app = load_app(store, integrations, runtime, cx);
        app.update(cx, |app, cx| app.start(false, cx));
        cx.run_until_parked();
        let window = main_window(&app, cx).unwrap();
        (app, window)
    }

    fn load_app(
        store: Store,
        integrations: Integrations,
        runtime: Handle,
        cx: &mut TestAppContext,
    ) -> Entity<IrisApp> {
        cx.update(|cx| {
            cx.set_quit_mode(QuitMode::Explicit);
            bind_actions(cx);
            let app = IrisApp::load(store, integrations, runtime, cx).unwrap();
            cx.set_global(Running(app.clone()));
            app
        })
    }

    fn device(name: &str, fullscreen: bool) -> SavedDevice {
        SavedDevice {
            name: name.into(),
            os: None,
            address: format!("{name}:7890"),
            alternate_addresses: Vec::new(),
            mac_addresses: Vec::new(),
            cert_sha256: [0; 32],
            prefs: HostSessionPrefs {
                fullscreen,
                ..Default::default()
            },
            custom_name: false,
        }
    }

    fn main_window(app: &Entity<IrisApp>, cx: &TestAppContext) -> Option<AnyWindowHandle> {
        app.read_with(cx, |app, _| match app.main {
            MainState::Open(window) => Some(window),
            _ => None,
        })
    }

    /// Notes the starts and stops, and tells the app of them as the real one does.
    #[derive(Clone, Default)]
    struct FakeHost {
        calls: Rc<RefCell<Vec<&'static str>>>,
        events: Rc<RefCell<Option<UnboundedSender<HostEvent>>>>,
    }

    impl FakeHost {
        fn answer(&self, call: &'static str, event: HostEvent) {
            self.calls.borrow_mut().push(call);
            let _ = self.events.borrow().as_ref().unwrap().send(event);
        }
    }

    impl HostBackendBridge for FakeHost {
        fn file_access(&self) -> &FileAccess {
            &FileAccess::FullSystem
        }
        fn subscribe(&self, events: UnboundedSender<HostEvent>) {
            let _ = events.send(HostEvent::Service(Some(ServiceState::NotInstalled)));
            self.events.replace(Some(events));
        }
        fn start(&self, port: u16) {
            self.answer("start", HostEvent::Listening { port });
        }
        fn stop(&self) {
            self.answer("stop", HostEvent::Stopped);
        }
        fn decide_pairing(&self, _: [u8; 32], _: bool) {}
        fn revoke(&self, _: [u8; 32]) {}
        fn set_remote_unlock(&self, _: bool) {}
    }

    /// An app that shares, with a saved device named `desk`, and what its tray shows.
    struct InTray {
        app: Entity<IrisApp>,
        main: AnyWindowHandle,
        host: FakeHost,
        store: Store,
        menu: Rc<RefCell<Vec<Entry>>>,
        commands: UnboundedSender<Command>,
        _runtime: tokio::runtime::Runtime,
        _folder: tempfile::TempDir,
    }

    impl InTray {
        fn open(close_to_tray: bool, cx: &mut TestAppContext) -> Self {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let folder = tempfile::tempdir().unwrap();
            let store = Store::at(folder.path().into());
            let config = AppConfig {
                auto_share: true,
                close_to_tray,
                ..Default::default()
            };
            store.save_config(&config).unwrap();
            store.save_devices(&[device("desk", false)]).unwrap();
            let host = FakeHost::default();
            let integrations = Integrations {
                host: Some(Box::new(host.clone())),
                ..Default::default()
            };
            let handle = runtime.handle().clone();
            let (app, main) = open_app(store.clone(), integrations, handle, cx);
            let menu = Rc::<RefCell<Vec<Entry>>>::default();
            let shown = menu.clone();
            let (commands, received) = mpsc::unbounded_channel();
            app.update(cx, |app, cx| {
                let tray = Box::new(move |menu: &[Entry]| {
                    shown.replace(menu.into());
                });
                app.show_tray(tray, received, cx);
                // The same on every system, except where a test wants it.
                app.has_dock = false;
            });
            Self {
                app,
                main,
                host,
                store,
                menu,
                commands,
                _runtime: runtime,
                _folder: folder,
            }
        }

        fn command(&self, command: Command, cx: &mut TestAppContext) {
            self.commands.send(command).unwrap();
            cx.run_until_parked();
        }

        fn quitting(&self, cx: &TestAppContext) -> bool {
            self.app.read_with(cx, |app, _| app.quitting)
        }
    }

    fn dispatch(action: impl gpui::Action, window: AnyWindowHandle, cx: &mut TestAppContext) {
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.update(|cx| cx.dispatch_action(&action));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn sharing_goes_on_in_the_tray_until_the_user_quits(cx: &mut TestAppContext) {
        let tray = InTray::open(true, cx);
        dispatch(CloseWindow, tray.main, cx);
        assert!(cx.windows().is_empty());
        assert!(!tray.quitting(cx));
        assert_eq!(*tray.host.calls.borrow(), ["start"]);

        // A double click opens one window.
        tray.commands.send(Command::Open).unwrap();
        tray.command(Command::Open, cx);
        assert_eq!(cx.windows().len(), 1);
        let main = main_window(&tray.app, cx).unwrap();
        let status = tray
            .app
            .read_with(cx, |app, cx| app.host.read(cx).state().status);
        assert_eq!(status, HostStatus::Listening { port: 7890 });
        assert_eq!(*tray.host.calls.borrow(), ["start"]);

        tray.command(Command::Connect("desk:7890".into()), cx);
        tray.command(Command::Connect("desk:7890".into()), cx);
        assert_eq!(cx.windows().len(), 2);

        dispatch(Quit, main, cx);
        assert!(tray.quitting(cx));
        assert!(cx.windows().is_empty());
        assert!(tray.app.read_with(cx, |app, _| app.tray.is_none()));
        assert_eq!(*tray.host.calls.borrow(), ["start", "stop"]);
        // The next start shares again.
        assert!(tray.store.load_config().unwrap().auto_share);
    }

    #[gpui::test]
    fn a_hidden_main_window_comes_back(cx: &mut TestAppContext) {
        let tray = InTray::open(true, cx);
        tray.app.update(cx, |app, _| app.has_dock = true);
        let hidden = |cx: &TestAppContext| {
            tray.app
                .read_with(cx, |app, _| matches!(app.main, MainState::Hidden(_)))
        };

        // The button in the title bar, then Cmd+W.
        assert!(!VisualTestContext::from_window(tray.main, cx).simulate_close());
        assert!(hidden(cx));
        tray.command(Command::Open, cx);
        assert_eq!(main_window(&tray.app, cx), Some(tray.main));
        dispatch(CloseWindow, tray.main, cx);
        assert!(hidden(cx));
        assert_eq!(cx.windows(), [tray.main]);
        assert!(!tray.quitting(cx));

        // The Dock's icon is enough to come back.
        tray.command(Command::Open, cx);
        tray.app.update(cx, |app, _| app.tray = None);
        assert!(!VisualTestContext::from_window(tray.main, cx).simulate_close());
        assert!(hidden(cx));
        assert!(!tray.app.read_with(cx, |app, _| app.accessory));
        assert!(!tray.quitting(cx));
        assert_eq!(*tray.host.calls.borrow(), ["start"]);

        dispatch(Quit, tray.main, cx);
        assert!(cx.windows().is_empty());
    }

    #[gpui::test]
    fn the_app_leaves_the_dock_while_only_the_tray_shows_it(cx: &mut TestAppContext) {
        let tray = InTray::open(true, cx);
        tray.app.update(cx, |app, _| app.has_dock = true);
        let accessory = |cx: &TestAppContext| tray.app.read_with(cx, |app, _| app.accessory);
        let close_other = |cx: &mut TestAppContext| {
            let mut others = cx.windows();
            others.retain(|window| *window != tray.main);
            assert_eq!(others.len(), 1);
            dispatch(CloseWindow, others[0], cx);
        };
        let events = tray.host.events.borrow().clone().unwrap();
        assert!(!accessory(cx));
        dispatch(CloseWindow, tray.main, cx);
        assert!(accessory(cx));
        tray.command(Command::Open, cx);
        assert!(!accessory(cx));

        // A session's window keeps the Dock's icon after the main one, and brings it back.
        tray.command(Command::Connect("desk:7890".into()), cx);
        dispatch(CloseWindow, tray.main, cx);
        assert!(!accessory(cx));
        close_other(cx);
        assert!(accessory(cx));
        tray.command(Command::Connect("desk:7890".into()), cx);
        assert!(!accessory(cx));
        close_other(cx);
        assert!(accessory(cx));

        // So do the windows of the host.
        let peer = PeerInfo {
            name: "laptop".into(),
            public_key: [1; 32],
        };
        let session = ActiveSessionInfo {
            session_id: 7,
            device_id: "AAAA".into(),
            device_name: "laptop".into(),
            permissions: SessionPermissions::default(),
            camera_monitor: false,
        };
        events.send(HostEvent::PairingRequested(peer)).unwrap();
        cx.run_until_parked();
        assert!(!accessory(cx));
        close_other(cx);
        assert!(accessory(cx));
        events.send(HostEvent::SessionStarted(session)).unwrap();
        cx.run_until_parked();
        assert!(!accessory(cx));
        // Cmd+W only minimizes it.
        close_other(cx);
        assert_eq!(cx.windows().len(), 2);
        assert!(!accessory(cx));
        events.send(HostEvent::SessionEnded(7)).unwrap();
        cx.run_until_parked();
        assert!(accessory(cx));

        // Quitting does not show the icon again.
        tray.command(Command::Quit, cx);
        assert!(cx.windows().is_empty());
        assert!(accessory(cx));
    }

    #[gpui::test]
    fn started_minimized_the_app_waits_in_the_tray(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let config = AppConfig {
            auto_share: true,
            close_to_tray: false,
            ..Default::default()
        };
        store.save_config(&config).unwrap();
        let host = FakeHost::default();
        let integrations = Integrations {
            host: Some(Box::new(host.clone())),
            ..Default::default()
        };
        let app = load_app(store, integrations, runtime.handle().clone(), cx);
        let (commands, received) = mpsc::unbounded_channel();
        app.update(cx, |app, cx| {
            app.has_dock = false;
            app.show_tray(Box::new(|_| {}), received, cx);
            app.start(true, cx);
        });
        cx.run_until_parked();
        let accessory = |cx: &TestAppContext| app.read_with(cx, |app, _| app.accessory);
        assert!(cx.windows().is_empty());
        assert!(accessory(cx));
        assert_eq!(*host.calls.borrow(), ["start"]);

        // A pairing request comes and goes.
        let peer = PeerInfo {
            name: "laptop".into(),
            public_key: [1; 32],
        };
        let events = host.events.borrow().clone().unwrap();
        events.send(HostEvent::PairingRequested(peer)).unwrap();
        cx.run_until_parked();
        assert!(!accessory(cx));
        dispatch(CloseWindow, cx.windows()[0], cx);
        assert!(cx.windows().is_empty());
        assert!(accessory(cx));
        assert!(!app.read_with(cx, |app, _| app.quitting));

        commands.send(Command::Open).unwrap();
        cx.run_until_parked();
        let main = main_window(&app, cx).unwrap();
        assert_eq!(cx.windows(), [main]);
        assert!(!accessory(cx));
        // From here on, the setting decides.
        dispatch(CloseWindow, main, cx);
        assert!(app.read_with(cx, |app, _| app.quitting));
    }

    #[gpui::test]
    fn the_setting_starts_the_app_in_the_tray(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        assert!(!starts_minimized(&store));
        store
            .update_config(|config| config.start_minimized = true)
            .unwrap();
        let handle = runtime.handle().clone();
        let app = load_app(store.clone(), Integrations::default(), handle, cx);
        let (commands, received) = mpsc::unbounded_channel();
        app.update(cx, |app, cx| {
            app.show_tray(Box::new(|_| {}), received, cx);
            app.start(starts_minimized(&store), cx);
        });
        cx.run_until_parked();
        assert!(cx.windows().is_empty());

        commands.send(Command::Open).unwrap();
        cx.run_until_parked();
        assert_eq!(cx.windows(), [main_window(&app, cx).unwrap()]);
    }

    #[gpui::test]
    fn started_minimized_without_an_icon_the_window_opens(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let handle = runtime.handle().clone();
        let app = load_app(store, Integrations::default(), handle, cx);
        app.update(cx, |app, cx| app.start(true, cx));
        cx.run_until_parked();
        assert!(main_window(&app, cx).is_some());
        assert!(!app.read_with(cx, |app, _| app.accessory));
    }

    #[gpui::test]
    fn the_dock_does_not_keep_the_app_with_close_to_tray_off(cx: &mut TestAppContext) {
        let tray = InTray::open(false, cx);
        tray.app.update(cx, |app, _| app.has_dock = true);
        assert!(VisualTestContext::from_window(tray.main, cx).simulate_close());
        dispatch(CloseWindow, tray.main, cx);
        assert!(tray.quitting(cx));
    }

    #[gpui::test]
    fn a_pairing_request_gets_a_window_while_the_main_one_is_closed(cx: &mut TestAppContext) {
        let tray = InTray::open(true, cx);
        dispatch(CloseWindow, tray.main, cx);
        assert!(cx.windows().is_empty());
        let peer = PeerInfo {
            name: "laptop".into(),
            public_key: [1; 32],
        };
        let events = tray.host.events.borrow().clone().unwrap();
        events.send(HostEvent::PairingRequested(peer)).unwrap();
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 1);
        assert_eq!(cx.update(|cx| cx.active_window()), Some(cx.windows()[0]));
        assert!(main_window(&tray.app, cx).is_none());

        tray.command(Command::Quit, cx);
        assert!(cx.windows().is_empty());
    }

    #[gpui::test]
    fn without_the_tray_the_last_window_quits(cx: &mut TestAppContext) {
        let tray = InTray::open(false, cx);
        tray.command(Command::Connect("desk:7890".into()), cx);
        let mut sessions = cx.windows();
        sessions.retain(|window| *window != tray.main);
        dispatch(CloseWindow, tray.main, cx);
        assert!(!tray.quitting(cx));
        dispatch(CloseWindow, sessions[0], cx);
        assert!(tray.quitting(cx));
        assert_eq!(*tray.host.calls.borrow(), ["start", "stop"]);
    }

    #[gpui::test]
    fn a_remote_user_is_never_without_a_window_until_the_app_quits(cx: &mut TestAppContext) {
        let tray = InTray::open(false, cx);
        let events = tray.host.events.borrow().clone().unwrap();
        let session = ActiveSessionInfo {
            session_id: 7,
            device_id: "AAAA".into(),
            device_name: "laptop".into(),
            permissions: SessionPermissions::default(),
            camera_monitor: false,
        };
        events.send(HostEvent::SessionStarted(session)).unwrap();
        cx.run_until_parked();
        dispatch(CloseWindow, tray.main, cx);
        let monitor = cx.windows()[0];
        // The last window, destroyed by the system.
        cx.update(|cx| close(monitor, cx));
        cx.run_until_parked();
        assert!(!tray.quitting(cx));
        assert_eq!(cx.windows().len(), 1);
        assert_ne!(cx.windows(), [monitor]);

        tray.command(Command::Quit, cx);
        assert!(cx.windows().is_empty());
    }

    #[gpui::test]
    fn an_icon_that_could_not_be_made_does_not_strand_the_app(cx: &mut TestAppContext) {
        let tray = InTray::open(true, cx);
        tray.app.update(cx, |app, _| app.tray = None);
        dispatch(CloseWindow, tray.main, cx);
        assert!(tray.quitting(cx));
    }

    #[gpui::test]
    fn the_tray_follows_sharing_and_the_saved_devices(cx: &mut TestAppContext) {
        let tray = InTray::open(true, cx);
        cx.run_until_parked();
        let shows = |entry: Entry| tray.menu.borrow().contains(&entry);
        let desk = |name: &str| Entry::Item(name.into(), Command::Connect("desk:7890".into()));
        assert!(shows(Entry::Label("Sharing: Active (:7890)".into())));
        assert!(shows(desk("desk")));

        tray.host.stop();
        let renamed = tray.store.rename_device("desk:7890", "attic");
        tray.app.update(cx, |app, cx| {
            app.devices
                .update(cx, |devices, cx| devices.show_saved(renamed, cx));
        });
        cx.run_until_parked();
        assert!(shows(Entry::Label("Sharing: Off".into())));
        assert!(shows(desk("attic")));
    }

    #[gpui::test]
    fn an_update_leads_to_the_settings_and_quits_once_installed(cx: &mut TestAppContext) {
        let tray = InTray::open(true, cx);
        let mut rail = VisualTestContext::from_window(tray.main, cx);
        assert!(rail.debug_bounds("update").is_none());
        let settings = tray.app.read_with(cx, |app, _| app.settings.clone());
        let found = Ok(Some(updater::tests::update("v9.9.9")));
        settings.update(cx, |settings, cx| settings.checked(found, false, cx));
        cx.run_until_parked();
        let pill = rail.debug_bounds("update").unwrap();
        rail.simulate_click(pill.center(), Modifiers::none());
        rail.run_until_parked();
        assert!(rail.debug_bounds("install-update").is_some());

        assert!(!tray.quitting(cx));
        let launch = updater::Launch::new("iris-test-no-such-program", []);
        settings.update(cx, |_, cx| cx.emit(UpdateReady(launch)));
        cx.run_until_parked();
        assert!(tray.quitting(cx));
        assert_eq!(*tray.host.calls.borrow(), ["start", "stop"]);
    }

    #[gpui::test]
    fn every_host_gets_a_window_of_its_own(cx: &mut TestAppContext) {
        // It never runs what it is given, so the sessions stay at "Connecting".
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let (app, main) = open_app(store, Integrations::default(), handle, cx);
        let connect = |name: &str, cx: &mut TestAppContext| {
            let target = SessionTarget {
                name: name.into(),
                address: format!("{name}:7890"),
                candidates: Vec::new(),
                pinned_cert: None,
            };
            let devices = app.read_with(cx, |app, _| app.devices.clone());
            devices.update(cx, |_, cx| cx.emit(ConnectRequested(target)));
        };
        let window_of = |index: usize, cx: &TestAppContext| {
            app.read_with(cx, |app, _| {
                app.sessions[index].window.as_ref().unwrap().window
            })
        };

        // The second request for `desk` comes before its window is there.
        for name in ["desk", "desk", "attic"] {
            connect(name, cx);
        }
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 3);
        let (desk, attic) = (window_of(0, cx), window_of(1, cx));
        connect("desk", cx);
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 3);
        assert_eq!(cx.update(|cx| cx.active_window()), Some(desk));

        let mut rail = VisualTestContext::from_window(main, cx);
        let entry = rail.debug_bounds("open-session-1").unwrap();
        rail.simulate_click(entry.center(), Modifiers::none());
        assert_eq!(cx.update(|cx| cx.active_window()), Some(attic));

        // The sessions use the same preferences as the settings page.
        for control in ["tab-settings", "edge-Left"] {
            rail.run_until_parked();
            let bounds = rail.debug_bounds(control).unwrap();
            rail.simulate_click(bounds.center(), Modifiers::none());
        }
        let toolbar = app.read_with(cx, |app, _| app.env.toolbar.clone());
        let edge = toolbar.read_with(cx, |toolbar, _| toolbar.prefs().edge);
        assert_eq!(edge, ToolbarEdge::Left);

        // Closed by the user, then opened again.
        desk.update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(window_of(0, cx), attic);
        assert!(app.read_with(cx, |app, _| app.sessions.len() == 1));
        connect("desk", cx);
        cx.run_until_parked();
        let desk = window_of(1, cx);

        // Sessions outlive the main window.
        main.update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 2);
        for window in [desk, attic] {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
        }
        cx.run_until_parked();
        assert!(cx.windows().is_empty());
    }

    #[gpui::test]
    fn a_monitor_has_one_window_beside_the_session(cx: &mut TestAppContext) {
        // It never runs what it is given.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        store.save_devices(&[device("desk", false)]).unwrap();
        let (app, main) = open_app(store, Integrations::default(), handle, cx);
        for expected in [2, 2] {
            let mut devices = VisualTestContext::from_window(main, cx);
            for selector in ["device-menu-0", "camera-mic"] {
                devices.run_until_parked();
                let bounds = devices.debug_bounds(selector).unwrap();
                devices.simulate_click(bounds.center(), Modifiers::none());
            }
            cx.run_until_parked();
            assert_eq!(cx.windows().len(), expected);
        }
        let monitor = app.read_with(cx, |app, _| {
            assert!(app.sessions.is_empty());
            app.monitors[0].1.unwrap()
        });
        monitor
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(app.read_with(cx, |app, _| app.monitors.is_empty()));
    }

    #[gpui::test]
    fn sessions_open_fullscreen_where_they_were_left_so(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        store
            .save_devices(&[device("desk", true), device("attic", false)])
            .unwrap();
        let (app, _) = open_app(store, Integrations::default(), handle, cx);
        for (name, expected) in [("desk", true), ("attic", false), ("unsaved", false)] {
            let target = SessionTarget {
                name: name.into(),
                address: format!("{name}:7890"),
                candidates: Vec::new(),
                pinned_cert: None,
            };
            app.update(cx, |app, cx| app.open_session(target, cx));
            cx.run_until_parked();
            let window = app.read_with(cx, |app, _| {
                let open = app.sessions.last().unwrap();
                open.window.as_ref().unwrap().window
            });
            let fullscreen = window.update(cx, |_, window, _| window.is_fullscreen());
            assert_eq!(fullscreen.unwrap(), expected, "{name}");
        }
        // The runtime must outlive the sessions.
        for window in cx.windows() {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
        }
        cx.run_until_parked();
    }
}
