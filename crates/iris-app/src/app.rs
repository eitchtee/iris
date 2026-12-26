//! The main window with its navigation rail, and a window for each session.

use std::rc::Rc;

use gpui::{
    div, prelude::*, px, rgb, size, AnyWindowHandle, App, Bounds, Context, Div, ElementId, Entity,
    FocusHandle, FontWeight, Role, SharedString, Stateful, Subscription, TitlebarOptions,
    WeakEntity, Window, WindowBounds, WindowId, WindowOptions,
};
use tokio::runtime::Handle;

use crate::icons::{self, IrisAssets};
use crate::integration::Integrations;
use crate::state::Store;
use crate::text_input;
use crate::toolbar_prefs::ToolbarPrefsStore;
use crate::ui::{dot, icon, muted, navigate_focus, theme, window_frame};
use crate::views::devices::{ConnectRequested, DevicesView, SessionTarget};
use crate::views::host::{status_color, HostView};
use crate::views::session::{session_title, SessionEnv, SessionEvent, SessionView};
use crate::views::settings::SettingsView;

/// Opens the main window and runs until every window is closed.
///
/// A host backend must use the identity from the same `store`: the UI shows its device ID.
pub fn run(store: Store, runtime: Handle, integrations: Integrations) {
    let application = gpui_platform::application().with_assets(IrisAssets);
    application.run(move |cx| {
        text_input::bind_keys(cx);
        // Sessions go on without the main window.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.open_window(window_options("Iris", cx), move |window, cx| {
            cx.new(|cx| Root::new(store, integrations, runtime, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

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

enum Root {
    Ready(Entity<IrisApp>),
    Failed(String),
}

impl Root {
    fn new(
        store: Store,
        integrations: Integrations,
        runtime: Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        match store.load_or_create_identity() {
            Ok(identity) => {
                let env = SessionEnv {
                    runtime,
                    identity,
                    device_name: gethostname::gethostname().to_string_lossy().into_owned(),
                    decoder: integrations.decoder.clone(),
                    files: None,
                    store: store.clone(),
                    toolbar: cx.new(|_| ToolbarPrefsStore::load(store.dir())),
                };
                Self::Ready(cx.new(|cx| IrisApp::new(store, env, integrations, window, cx)))
            }
            Err(error) => Self::Failed(format!("Iris cannot load this device's identity: {error}")),
        }
    }
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        window_frame().map(|root| match self {
            Self::Ready(app) => root.child(app.clone()),
            Self::Failed(error) => root.p_8().child(error.clone()),
        })
    }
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

struct IrisApp {
    env: Rc<SessionEnv>,
    tab: Tab,
    devices: Entity<DevicesView>,
    host: Entity<HostView>,
    settings: Entity<SettingsView>,
    sessions: Vec<OpenSession>,
    focus: FocusHandle,
    _subscriptions: [Subscription; 3],
}

impl IrisApp {
    fn new(
        store: Store,
        mut env: SessionEnv,
        integrations: Integrations,
        window: &mut Window,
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
        let host = cx.new(|cx| HostView::new(store, host, device_id, device_name, cx));
        let settings = cx.new(|cx| SettingsView::new(env.toolbar.clone(), cx));
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            _subscriptions: [
                cx.subscribe(&devices, |this, _, ConnectRequested(target), cx| {
                    this.open_session(target.clone(), cx);
                }),
                // The rail shows the sharing status.
                cx.observe(&host, |_, _, cx| cx.notify()),
                cx.on_window_closed({
                    let app = cx.weak_entity();
                    move |cx, closed| {
                        let _ = app.update(cx, |app, cx| app.window_closed(closed, cx));
                    }
                }),
            ],
            env: Rc::new(env),
            tab: Tab::Devices,
            devices,
            host,
            settings,
            sessions: Vec::new(),
            focus,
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
            // Fails if the main window was closed meanwhile; the session needs no one else.
            let _ = app.update(cx, |app, cx| app.session_opened(&view, handle, cx));
            cx.new(|_| SessionWindow(view))
        });
        cx.spawn(async move |this, cx| {
            let Err(error) = opening.await else { return };
            let _ = this.update(cx, |this, cx| {
                this.sessions.retain(|open| open.address != address);
                this.devices.update(cx, |devices, cx| {
                    devices.fail(format!("Could not open a window: {error}"), cx);
                });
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
            .w(px(220.))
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
                    )
                    .child(muted(concat!("v", env!("CARGO_PKG_VERSION")))),
            )
            .child(self.tab("tab-devices", icons::MONITOR, "Devices", Tab::Devices, cx))
            .child(self.tab("tab-host", icons::SHARE, "Share this device", Tab::Host, cx))
            .child(self.tab(
                "tab-settings",
                icons::SETTINGS,
                "Settings",
                Tab::Settings,
                cx,
            ))
            .children(self.open_sessions(cx))
            .child(div().flex_1())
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
        let color = if selected { theme::TEXT } else { theme::MUTED };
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
                .pt_4()
                .child(muted("Open sessions").px_3())
                .children(items)
        })
    }

    fn host_pill(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let state = self.host.read(cx).state();
        let (color, text) = match state.pending.len() {
            0 => (
                status_color(state),
                match state.status_label() {
                    label if label == "Stopped" => "Not sharing".into(),
                    label => label,
                },
            ),
            1 => (theme::WARNING, "1 pairing request".into()),
            count => (theme::WARNING, format!("{count} pairing requests")),
        };
        rail_item("host-status", text.clone())
            .role(Role::Button)
            .border_color(rgb(theme::BORDER))
            .text_size(px(12.))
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
        .h(px(34.))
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
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::*;
    use crate::state::{HostSessionPrefs, SavedDevice};
    use crate::toolbar_prefs::ToolbarEdge;

    #[gpui::test]
    fn every_host_gets_a_window_of_its_own(cx: &mut TestAppContext) {
        // It never runs what it is given, so the sessions stay at "Connecting".
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let main = cx
            .add_window(|window, cx| Root::new(store, Integrations::default(), handle, window, cx));
        let app = main
            .read_with(cx, |root, _| match root {
                Root::Ready(app) => app.clone(),
                Root::Failed(error) => panic!("{error}"),
            })
            .unwrap();
        let connect = |name: &str, cx: &mut TestAppContext| {
            let target = SessionTarget {
                name: name.into(),
                address: format!("{name}:7890"),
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

        let mut rail = VisualTestContext::from_window(main.into(), cx);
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
        drop(app);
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
    fn sessions_open_fullscreen_where_they_were_left_so(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let device = |name: &str, fullscreen| SavedDevice {
            name: name.into(),
            os: None,
            address: format!("{name}:7890"),
            cert_sha256: [0; 32],
            prefs: HostSessionPrefs {
                fullscreen,
                ..Default::default()
            },
            custom_name: false,
        };
        store
            .save_devices(&[device("desk", true), device("attic", false)])
            .unwrap();
        let main = cx
            .add_window(|window, cx| Root::new(store, Integrations::default(), handle, window, cx));
        for (name, expected) in [("desk", true), ("attic", false), ("unsaved", false)] {
            main.update(cx, |root, _, cx| {
                let Root::Ready(app) = root else {
                    panic!("no identity")
                };
                let target = SessionTarget {
                    name: name.into(),
                    address: format!("{name}:7890"),
                    pinned_cert: None,
                };
                app.update(cx, |app, cx| app.open_session(target, cx));
            })
            .unwrap();
            cx.run_until_parked();
            let window = main
                .read_with(cx, |root, cx| match root {
                    Root::Ready(app) => {
                        let open = app.read(cx).sessions.last().unwrap();
                        open.window.as_ref().unwrap().window
                    }
                    Root::Failed(error) => panic!("{error}"),
                })
                .unwrap();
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
