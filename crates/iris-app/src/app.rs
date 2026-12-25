//! Window, navigation rail and the wiring between views.

use std::rc::Rc;

use gpui::{
    div, prelude::*, px, rgb, size, Bounds, Context, Div, Entity, FocusHandle, FontWeight,
    KeyDownEvent, Role, SharedString, Stateful, Subscription, TitlebarOptions, Window,
    WindowBounds, WindowOptions,
};
use tokio::runtime::Handle;

use crate::integration::Integrations;
use crate::state::Store;
use crate::text_input;
use crate::ui::{dot, muted, theme};
use crate::views::devices::{ConnectRequested, DevicesView, SessionTarget};
use crate::views::host::{status_color, HostView};
use crate::views::session::{SessionEnv, SessionEvent, SessionView};

/// Opens the window and runs until it is closed.
///
/// A host backend must use the identity from the same `store`: the UI shows its device ID.
pub fn run(store: Store, integrations: Integrations) -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let handle = runtime.handle().clone();
    gpui_platform::application().run(move |cx| {
        text_input::bind_keys(cx);
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(820.), px(520.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Iris".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        cx.open_window(options, move |window, cx| {
            cx.new(|cx| Root::new(store, integrations, handle, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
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
                };
                Self::Ready(cx.new(|cx| IrisApp::new(store, env, integrations, window, cx)))
            }
            Err(error) => Self::Failed(format!("Iris cannot load this device's identity: {error}")),
        }
    }
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(rgb(theme::BACKGROUND))
            .text_color(rgb(theme::TEXT))
            .text_size(px(14.))
            .font_family(if cfg!(target_os = "macos") {
                ".SystemUIFont"
            } else {
                "Segoe UI"
            })
            .map(|root| match self {
                Self::Ready(app) => root.child(app.clone()),
                Self::Failed(error) => root.p_8().child(error.clone()),
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Devices,
    Host,
    Session,
}

struct Session {
    view: Entity<SessionView>,
    _subscriptions: [Subscription; 2],
}

struct IrisApp {
    env: Rc<SessionEnv>,
    tab: Tab,
    devices: Entity<DevicesView>,
    host: Entity<HostView>,
    session: Option<Session>,
    focus: FocusHandle,
    _subscriptions: [Subscription; 2],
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
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            _subscriptions: [
                cx.subscribe_in(&devices, window, |this, _, event, window, cx| {
                    let ConnectRequested(target) = event;
                    this.open_session(target.clone(), window, cx);
                }),
                // The rail shows the sharing status.
                cx.observe(&host, |_, _, cx| cx.notify()),
            ],
            env: Rc::new(env),
            tab: Tab::Devices,
            devices,
            host,
            session: None,
            focus,
        }
    }

    /// Replaces the session that is open, which ends it.
    fn open_session(&mut self, target: SessionTarget, window: &mut Window, cx: &mut Context<Self>) {
        let env = self.env.clone();
        let view = cx.new(|cx| SessionView::new(env, target, window, cx));
        self.session = Some(Session {
            _subscriptions: [
                cx.subscribe_in(&view, window, Self::session_event),
                // The rail hides while the session is immersive.
                cx.observe(&view, |_, _, cx| cx.notify()),
            ],
            view,
        });
        self.show(Tab::Session, window, cx);
    }

    fn session_event(
        &mut self,
        session: &Entity<SessionView>,
        event: &SessionEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SessionEvent::Connected(host) => {
                let address = session.read(cx).target().address.clone();
                self.devices.update(cx, |devices, cx| {
                    devices.remember(address, host, cx);
                });
                if self.tab == Tab::Session {
                    session.update(cx, |session, cx| session.back_to_screen(window, cx));
                }
            }
            SessionEvent::Closed => {
                self.session = None;
                self.show(Tab::Devices, window, cx);
            }
        }
    }

    fn show(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        // Also takes the keyboard away from a session that is no longer visible.
        self.focus.focus(window, cx);
        if let (Tab::Session, Some(session)) = (tab, &self.session) {
            let view = session.view.clone();
            view.update(cx, |session, cx| session.back_to_screen(window, cx));
        }
        cx.notify();
    }

    fn navigate_focus(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "tab" {
            return;
        }
        if event.keystroke.modifiers.shift {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        cx.stop_propagation();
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
            .child(self.tab("tab-devices", "Devices", Tab::Devices, cx))
            .child(self.tab("tab-host", "Share this device", Tab::Host, cx))
            .children(self.session.as_ref().map(|session| {
                let session = session.view.read(cx);
                let color = if session.is_live() {
                    theme::ONLINE
                } else {
                    theme::FAINT
                };
                self.tab("tab-session", "Active session", Tab::Session, cx)
                    .child(div().flex_1())
                    .child(dot(color))
            }))
            .child(div().flex_1())
            .child(self.host_pill(cx))
    }

    fn tab(
        &self,
        id: &'static str,
        label: &'static str,
        tab: Tab,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = self.tab == tab;
        rail_item(id, label)
            .role(Role::Tab)
            .aria_selected(selected)
            .when(selected, |item| {
                item.bg(rgb(theme::RAISED)).text_color(rgb(theme::TEXT))
            })
            .child(label)
            .on_click(cx.listener(move |this, _, window, cx| this.show(tab, window, cx)))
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

fn rail_item(id: &'static str, label: impl Into<SharedString>) -> Stateful<Div> {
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
        let session = self.session.as_ref().filter(|_| self.tab == Tab::Session);
        let immersive = session.is_some_and(|session| session.view.read(cx).immersive());
        let content = match (self.tab, session) {
            (_, Some(session)) => session.view.clone().into_any_element(),
            (Tab::Host, _) => self.host.clone().into_any_element(),
            _ => self.devices.clone().into_any_element(),
        };
        div()
            .id("app")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::navigate_focus))
            .size_full()
            .flex()
            .when(!immersive, |app| app.child(self.rail(cx)))
            .child(div().flex_1().h_full().min_w_0().child(content))
    }
}
