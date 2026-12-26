//! Sharing this device: status, pairing requests, trusted clients and what the OS still blocks.

use std::rc::Rc;
use std::time::Duration;

use gpui::{
    div, prelude::*, px, rgb, App, Context, Div, Entity, EventEmitter, FontWeight, Stateful, Task,
    Window,
};
use iris_host::{cli, BlockedClient, FileAccess, SessionPermissions};
use iris_proto::auth::DeviceId;
use tokio::sync::mpsc;

use crate::host_windows::{HostWindow, WindowRequested};
use crate::integration::HostBackendBridge;
use crate::state::{
    AppConfig, HostEvent, HostPanelState, HostStatus, PeerInfo, ServiceState, Store,
};
use crate::text_input::TextInput;
use crate::ui::{self, button, card, dot, notice, row, theme, title_and_detail, ButtonKind};
use crate::views::devices::Rename;

const PERMISSION_CHECK: Duration = Duration::from_secs(5);
/// Whether this system has a service that can share instead of the app.
const HAS_SERVICE: bool = cfg!(any(windows, target_os = "macos"));
const SERVICE_ACTIVE: &str = if cfg!(target_os = "macos") {
    "While Iris is open — Lock Screen enabled"
} else {
    "While Iris is open — Lock Screen & UAC enabled"
};

impl EventEmitter<WindowRequested> for HostView {}

pub struct HostView {
    store: Store,
    /// `None` when this build cannot host.
    backend: Option<Rc<dyn HostBackendBridge>>,
    /// Its `service` only counts as running while that shares, so that the tray and the sidebar
    /// don't say so while it is paused.
    state: HostPanelState,
    /// What the system says about the service.
    service: Option<ServiceState>,
    blocked: Vec<BlockedClient>,
    config: AppConfig,
    /// Sharing starts once the system has told that the service does not share already.
    start_unless_service: bool,
    /// Sharing was on when remote unlock was enabled, and goes on if that fails.
    resume_sharing: bool,
    /// Nobody asked for the update that is going on, so nobody needs to know if it fails.
    auto_updating: bool,
    device_id: DeviceId,
    device_name: String,
    port: Entity<TextInput>,
    /// By public key.
    rename: Option<Rename<[u8; 32]>>,
    _events: Task<()>,
    _blocked: Task<()>,
    _permissions: Task<()>,
}

impl HostView {
    pub fn new(
        store: Store,
        backend: Option<Box<dyn HostBackendBridge>>,
        device_id: DeviceId,
        device_name: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut state = HostPanelState::default();
        let config = store.load_config().unwrap_or_else(|error| {
            state.error = Some(format!("Could not load settings: {error}"));
            AppConfig::default()
        });
        let (sender, mut events) = mpsc::unbounded_channel();
        let (blocked_sender, mut blocked) = mpsc::unbounded_channel();
        let backend: Option<Rc<dyn HostBackendBridge>> = backend.map(Rc::from);
        if let Some(backend) = &backend {
            backend.subscribe_blocked(blocked_sender);
            backend.subscribe(sender);
            if config.auto_share {
                state.starting();
                if !HAS_SERVICE {
                    backend.start(config.host_port);
                }
            }
        }
        Self {
            port: cx.new(|cx| TextInput::new("Port", "7890", config.host_port.to_string(), cx)),
            _events: cx.spawn(async move |this, cx| {
                while let Some(event) = events.recv().await {
                    let update = this.update(cx, |this, cx| {
                        this.host_event(event, cx);
                    });
                    if update.is_err() {
                        return;
                    }
                }
            }),
            _blocked: cx.spawn(async move |this, cx| {
                while let Some(blocked) = blocked.recv().await {
                    let update = this.update(cx, |this, cx| {
                        this.blocked = blocked;
                        cx.notify();
                    });
                    if update.is_err() {
                        return;
                    }
                }
            }),
            // macOS does not announce permission changes, so look again now and then.
            _permissions: cx.spawn(async move |this, cx| {
                while cfg!(target_os = "macos") {
                    cx.background_executor().timer(PERMISSION_CHECK).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        return;
                    }
                }
            }),
            start_unless_service: HAS_SERVICE && backend.is_some() && config.auto_share,
            store,
            backend,
            state,
            service: None,
            blocked: Vec::new(),
            config,
            resume_sharing: false,
            auto_updating: false,
            rename: None,
            device_id,
            device_name,
        }
    }

    pub fn state(&self) -> &HostPanelState {
        &self.state
    }

    fn toggle_sharing(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.start_unless_service = false;
        if self.service_runs() {
            // Until Iris is opened again, so there is nothing to save.
            if self.state.status == HostStatus::Stopped {
                self.state.starting();
                backend.start(self.config.host_port);
            } else {
                backend.stop();
            }
            cx.notify();
            return;
        }
        if self.state.status == HostStatus::Stopped {
            let port = self.port.read(cx).text().trim().parse().ok();
            let Some(host_port) = port.filter(|port| *port != 0) else {
                self.state.error = Some("The port must be a number from 1 to 65535".into());
                cx.notify();
                return;
            };
            self.state.starting();
            self.config.host_port = host_port;
            self.config.auto_share = true;
            backend.start(host_port);
        } else {
            self.config.auto_share = false;
            backend.stop();
        }
        self.save_config();
        cx.notify();
    }

    fn service_runs(&self) -> bool {
        self.service == Some(ServiceState::Running)
    }

    /// Ends sharing until the app is opened again. `state` tells when it is over.
    pub fn suspend(&self) {
        if let Some(backend) = &self.backend {
            backend.stop();
        }
    }

    fn save_config(&mut self) {
        let AppConfig {
            host_port,
            auto_share,
            ..
        } = self.config;
        // The settings page changes the rest.
        let saved = self.store.update_config(|config| {
            config.host_port = host_port;
            config.auto_share = auto_share;
        });
        if let Err(error) = saved {
            self.state.error = Some(format!("Could not save settings: {error}"));
        }
    }

    fn host_event(&mut self, event: HostEvent, cx: &mut Context<Self>) {
        let service_told = matches!(event, HostEvent::Service(_));
        let update = event == HostEvent::ServiceOutdated && !self.state.changing_unlock;
        let mut hide_error = false;
        if let HostEvent::RemoteUnlockChanged(result) = &event {
            hide_error = std::mem::take(&mut self.auto_updating);
            let resume = std::mem::take(&mut self.resume_sharing) && result.is_err();
            if let Some(backend) = self.backend.as_ref().filter(|_| resume) {
                self.state.starting();
                backend.start(self.config.host_port);
                self.config.auto_share = true;
                self.save_config();
            }
        }
        self.state.service = self.service;
        self.state.apply(event);
        self.service = self.state.service;
        if hide_error {
            self.state.error = None;
        }
        if service_told {
            self.start_unless_service_runs();
        }
        if update {
            self.set_remote_unlock(true, cx);
            self.auto_updating = true;
        }
        let shares = matches!(self.state.status, HostStatus::Listening { .. });
        if self.service_runs() && !shares {
            self.state.service = Some(ServiceState::Stopped);
        }
        cx.notify();
    }

    /// Either the service shares this device or the app does, as they use the same port.
    /// The backend connects to a running service without being told to.
    fn start_unless_service_runs(&mut self) {
        let start = std::mem::take(&mut self.start_unless_service) && !self.service_runs();
        if let Some(backend) = self.backend.as_ref().filter(|_| start) {
            backend.start(self.config.host_port);
        }
    }

    fn set_remote_unlock(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.state.changing_unlock = true;
        self.state.error = None;
        if enabled {
            self.resume_sharing = !self.service_runs() && self.state.status != HostStatus::Stopped;
            // The service has the port from now on.
            self.config.auto_share = false;
            self.save_config();
        }
        backend.set_remote_unlock(enabled);
        cx.notify();
    }

    pub fn decide(&mut self, public_key: [u8; 32], accepted: bool, cx: &mut Context<Self>) {
        if self.state.take_pending(&public_key).is_some() {
            if let Some(backend) = &self.backend {
                backend.decide_pairing(public_key, accepted);
            }
        }
        cx.notify();
    }

    pub fn block(&self, public_key: [u8; 32], name: String) {
        if let Some(backend) = &self.backend {
            backend.block(public_key, name);
        }
    }

    pub fn set_permissions(
        &mut self,
        session_id: u64,
        permissions: SessionPermissions,
        cx: &mut Context<Self>,
    ) {
        let mut sessions = self.state.sessions.iter_mut();
        if let Some(session) = sessions.find(|s| s.session_id == session_id) {
            session.permissions = permissions;
            if let Some(backend) = &self.backend {
                backend.set_session_permissions(session_id, permissions);
            }
        }
        cx.notify();
    }

    pub fn disconnect(&self, session_id: u64) {
        if let Some(backend) = &self.backend {
            backend.disconnect_session(session_id);
        }
    }

    fn save_name(&mut self, cx: &mut Context<Self>) {
        let Some(rename) = &self.rename else {
            return;
        };
        let name = rename.name(cx);
        if name.is_empty() {
            return;
        }
        if let Some(backend) = &self.backend {
            backend.rename(rename.key, name);
        }
        self.cancel_rename(cx);
    }

    fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        self.rename = None;
        cx.notify();
    }

    fn sharing_card(&self, cx: &mut Context<Self>) -> Div {
        let stopped = self.state.status == HostStatus::Stopped;
        let by_service = self.service_runs();
        let shared_by_service = self.state.shared_by_service();
        let available = self.backend.is_some();
        let enabled = available && !self.state.changing_unlock;
        let (label, kind) = if stopped {
            ("Start sharing", ButtonKind::Primary)
        } else {
            ("Stop sharing", ButtonKind::Danger)
        };
        let status = if shared_by_service {
            "Sharing via Remote Unlock Service".into()
        } else if by_service && stopped {
            "Paused (Remote Unlock Service)".into()
        } else if available {
            self.state.status_label()
        } else {
            "Sharing is not available in this build".into()
        };
        let port = if by_service {
            // shortcut: `install-service.ps1 -Port` can set another, ask the service if that matters.
            div().child(cli::Options::default().port.to_string())
        } else if stopped {
            div().w(px(120.)).child(self.port.clone())
        } else {
            // The field would suggest that the port can change while sharing.
            div().child(self.port.read(cx).text().to_owned())
        };
        card()
            .child(
                row(true)
                    .py_5()
                    .child(dot(status_color(&self.state)))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(status)
                            .when(shared_by_service, |status| {
                                status.child(ui::muted(SERVICE_ACTIVE))
                            }),
                    )
                    .child(
                        button("toggle-sharing", label, kind, enabled)
                            .debug_selector(|| "toggle-sharing".into())
                            .h(px(44.))
                            .px_6()
                            .text_size(px(15.))
                            .when(enabled, |button| {
                                button.on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_sharing(cx);
                                }))
                            }),
                    ),
            )
            .child(detail("Device ID", self.device_id.to_string()))
            .child(detail("Name", self.device_name.clone()))
            .children(self.backend.as_ref().map(|backend| {
                let access = match backend.file_access() {
                    FileAccess::FullSystem => "Full system access (all drives & folders)".into(),
                    FileAccess::Jailed(folder) => folder.display().to_string(),
                };
                detail("File transfer", access)
            }))
            .child(row(false).child(label_cell("Port")).child(port))
    }

    /// Remote users can click here, so what decides about them is in windows of its own.
    fn window_row(
        &self,
        index: usize,
        name: Div,
        label: &'static str,
        shows: HostWindow,
        cx: &mut Context<Self>,
    ) -> Div {
        row(index == 0).child(name).child(
            button((label, index), label, ButtonKind::Secondary, true)
                .debug_selector(|| format!("{label}-{index}"))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(WindowRequested(shows)))),
        )
    }

    fn pairing_requests(&self, cx: &mut Context<Self>) -> Div {
        let requests = self.state.pending.iter().enumerate();
        card()
            .border_color(rgb(theme::WARNING))
            .children(requests.map(|(index, peer)| {
                let shows = HostWindow::Pairing(peer.public_key);
                self.window_row(index, peer_name(peer), "Review", shows, cx)
            }))
    }

    fn active_sessions(&self, cx: &mut Context<Self>) -> Div {
        let sessions = self.state.sessions.iter().enumerate();
        card().children(sessions.map(|(index, session)| {
            let name = title_and_detail(session.device_name.clone(), session.device_id.clone());
            let shows = HostWindow::Session(session.session_id);
            self.window_row(index, name, "Manage", shows, cx)
        }))
    }

    fn trusted_clients(&self, cx: &mut Context<Self>) -> Div {
        if self.state.trusted.is_empty() {
            return ui::empty("Devices you approve can connect without asking again.");
        }
        card().children(self.state.trusted.iter().enumerate().map(|(index, peer)| {
            let key = peer.public_key;
            if let Some(rename) = self.rename.iter().find(|rename| rename.key == key) {
                return row(index == 0).child(rename.editor(
                    Self::save_name,
                    Self::cancel_rename,
                    cx,
                ));
            }
            let name = peer.name.clone();
            row(index == 0)
                .child(peer_name(peer))
                .child(
                    button(("rename", index), "Rename", ButtonKind::Secondary, true)
                        .debug_selector(|| format!("rename-{index}"))
                        .aria_description(peer.name.clone())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let rename = Rename::start(key, &name, Self::save_name, window, cx);
                            this.rename = Some(rename);
                            cx.notify();
                        })),
                )
                .child(
                    button(("revoke", index), "Revoke", ButtonKind::Danger, true)
                        .aria_description(peer.name.clone())
                        .on_click(cx.listener(move |this, _, _, _| {
                            if let Some(backend) = &this.backend {
                                backend.revoke(key);
                            }
                        })),
                )
                .child(
                    button(("block", index), "Block", ButtonKind::Danger, true)
                        .debug_selector(|| format!("block-{index}"))
                        .aria_description(peer.name.clone())
                        .on_click(cx.listener({
                            let name = peer.name.clone();
                            move |this, _, _, _| this.block(key, name.clone())
                        })),
                )
        }))
    }

    fn blocked_clients(&self, cx: &mut Context<Self>) -> Div {
        card().children(self.blocked.iter().enumerate().map(|(index, client)| {
            let id = client.device_id.clone();
            row(index == 0)
                .child(title_and_detail(client.name.clone(), id.clone()))
                .child(
                    button(("unblock", index), "Unblock", ButtonKind::Secondary, true)
                        .debug_selector(|| format!("unblock-{index}"))
                        .aria_description(client.name.clone())
                        .on_click(cx.listener(move |this, _, _, _| {
                            if let Some(backend) = &this.backend {
                                backend.unblock(id.clone());
                            }
                        })),
                )
        }))
    }

    fn unlock_button(&self, installed: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let (label, kind) = match (self.state.changing_unlock, installed) {
            (true, _) => ("Waiting for an administrator…", ButtonKind::Secondary),
            (false, true) => ("Disable Remote Unlock", ButtonKind::Danger),
            (false, false) => ("Enable Remote Unlock", ButtonKind::Primary),
        };
        let enabled = !self.state.changing_unlock;
        button("remote-unlock", label, kind, enabled)
            .debug_selector(|| "remote-unlock".into())
            .when(enabled, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    this.set_remote_unlock(!installed, cx);
                }))
            })
    }

    /// Shown after an update that was declined or failed.
    fn update_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        button(
            "update-service",
            "Update Service",
            ButtonKind::Primary,
            true,
        )
        .debug_selector(|| "update-service".into())
        .on_click(cx.listener(|this, _, _, cx| this.set_remote_unlock(true, cx)))
    }

    fn readiness(&self, cx: &mut Context<Self>) -> Div {
        let checks = platform_checks(self.service);
        card().children(checks.into_iter().enumerate().map(|(index, check)| {
            let (color, status) = match check.ready {
                Some(true) => (theme::ONLINE, "Ready"),
                Some(false) => (theme::WARNING, "Needs attention"),
                None => (theme::FAINT, "Unknown"),
            };
            row(index == 0)
                .child(dot(color))
                .child(title_and_detail(check.name, check.detail))
                .child(ui::muted(status))
                .children(
                    check
                        .grant
                        .filter(|_| check.ready == Some(false))
                        .map(|grant| {
                            button("grant-access", "Grant Access", ButtonKind::Primary, true)
                                .aria_description(check.name)
                                .on_click(move |_, _, cx| grant(cx))
                        }),
                )
                .children(
                    (check.installed == Some(true)
                        && self.state.service_outdated
                        && !self.state.changing_unlock)
                        .then(|| self.update_button(cx)),
                )
                .children(
                    check
                        .installed
                        .filter(|_| self.backend.is_some())
                        .map(|installed| self.unlock_button(installed, cx)),
                )
        }))
    }
}

pub fn status_color(state: &HostPanelState) -> u32 {
    match state.status {
        _ if state.shared_by_service() => theme::ONLINE,
        HostStatus::Stopped => theme::FAINT,
        HostStatus::Starting => theme::WARNING,
        HostStatus::Listening { .. } => theme::ONLINE,
    }
}

fn label_cell(label: &'static str) -> Div {
    div()
        .w(px(96.))
        .flex_none()
        .text_color(rgb(theme::MUTED))
        .child(label)
}

fn detail(label: &'static str, value: String) -> Div {
    row(false)
        .child(label_cell(label))
        .child(div().flex_1().min_w_0().child(value))
}

fn peer_name(peer: &PeerInfo) -> Div {
    title_and_detail(peer.name.clone(), peer.device_id().to_string())
}

struct Check {
    name: &'static str,
    detail: &'static str,
    /// `None` when nothing can tell.
    ready: Option<bool>,
    /// For remote unlock, if known.
    installed: Option<bool>,
    /// Asks the user for what is missing.
    grant: Option<fn(&mut App)>,
}

fn remote_unlock_check(service: Option<ServiceState>) -> Check {
    let detail = match service {
        Some(ServiceState::Running) => SERVICE_ACTIVE,
        Some(ServiceState::Stopped) => "The service is installed but not running",
        Some(ServiceState::NotInstalled) if cfg!(target_os = "macos") => {
            "Lets a service share the desktop and the lock screen while Iris is open"
        }
        Some(ServiceState::NotInstalled) => {
            "Lets approved devices see and use the lock screen and UAC prompts"
        }
        None => "Could not find out about the service",
    };
    Check {
        name: "Remote unlock",
        detail,
        ready: service.map(|s| s == ServiceState::Running),
        installed: service.map(|s| s != ServiceState::NotInstalled),
        grant: None,
    }
}

#[cfg(not(target_os = "macos"))]
fn platform_checks(service: Option<ServiceState>) -> Vec<Check> {
    vec![remote_unlock_check(service)]
}

#[cfg(target_os = "macos")]
fn platform_checks(service: Option<ServiceState>) -> Vec<Check> {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }
    fn grant_screen_recording(cx: &mut App) {
        // Also adds Iris to the list in the settings. SAFETY: no preconditions.
        unsafe { CGRequestScreenCaptureAccess() };
        cx.open_url(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
        );
    }
    vec![
        Check {
            name: "Screen Recording",
            detail: "Lets viewers see this screen",
            // SAFETY: no preconditions.
            ready: Some(unsafe { CGPreflightScreenCaptureAccess() }),
            installed: None,
            grant: Some(grant_screen_recording),
        },
        Check {
            name: "Accessibility",
            detail: "Lets viewers use the keyboard and pointer",
            ready: Some(iris_input_capture::accessibility_permission_granted()),
            installed: None,
            grant: None,
        },
        remote_unlock_check(service),
    ]
}

impl Render for HostView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sharing = self.sharing_card(cx);
        let trusted = self.trusted_clients(cx);
        let pairing = (!self.state.pending.is_empty())
            .then(|| ui::section("Waiting for your approval").child(self.pairing_requests(cx)));
        let sessions = (!self.state.sessions.is_empty())
            .then(|| ui::section("Connected now").child(self.active_sessions(cx)));
        let blocked = (!self.blocked.is_empty())
            .then(|| ui::section("Blocked devices").child(self.blocked_clients(cx)));
        ui::page("Share this device")
            .children(self.state.error.clone().map(|e| notice(e, theme::DANGER)))
            .children(pairing)
            .children(sessions)
            .child(sharing.flex_none())
            .child(ui::section("Trusted clients").child(trusted))
            .children(blocked)
            .child(ui::section("Readiness").child(self.readiness(cx)))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{Modifiers, TestAppContext};
    use iris_proto::auth::DeviceIdentity;

    use super::*;
    use crate::text_input::bind_keys;

    type Renames = Rc<RefCell<Vec<([u8; 32], String)>>>;

    type BlockedSender = Rc<RefCell<Option<mpsc::UnboundedSender<Vec<BlockedClient>>>>>;

    /// The port of each start, with `None` for each stop, the renames, the changes of remote
    /// unlock, who was blocked and unblocked, and where to send the list of blocked devices.
    #[derive(Clone, Default)]
    struct Calls(
        Rc<RefCell<Vec<Option<u16>>>>,
        Renames,
        Rc<RefCell<Vec<bool>>>,
        Rc<RefCell<Vec<String>>>,
        BlockedSender,
    );

    impl HostBackendBridge for Calls {
        fn file_access(&self) -> &FileAccess {
            &FileAccess::FullSystem
        }
        fn subscribe(&self, _: mpsc::UnboundedSender<HostEvent>) {}
        fn start(&self, port: u16) {
            self.0.borrow_mut().push(Some(port));
        }
        fn stop(&self) {
            self.0.borrow_mut().push(None);
        }
        fn decide_pairing(&self, _: [u8; 32], _: bool) {}
        fn revoke(&self, _: [u8; 32]) {}
        fn subscribe_blocked(&self, blocked: mpsc::UnboundedSender<Vec<BlockedClient>>) {
            self.4.replace(Some(blocked));
        }
        fn block(&self, _: [u8; 32], name: String) {
            self.3.borrow_mut().push(format!("block {name}"));
        }
        fn unblock(&self, device_id: String) {
            self.3.borrow_mut().push(format!("unblock {device_id}"));
        }
        fn rename(&self, public_key: [u8; 32], label: String) {
            self.1.borrow_mut().push((public_key, label));
        }
        fn set_remote_unlock(&self, enabled: bool) {
            self.2.borrow_mut().push(enabled);
        }
    }

    #[gpui::test]
    fn trusted_clients_are_renamed_in_place(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let calls = Calls::default();
        let backend = Box::new(calls.clone());
        let id = DeviceIdentity::generate().device_id();
        let (view, cx) =
            cx.add_window_view(|_, cx| HostView::new(store, Some(backend), id, "desk".into(), cx));
        view.update(cx, |view, cx| {
            let peers = [1, 2].map(|key| PeerInfo {
                name: "laptop".into(),
                public_key: [key; 32],
            });
            view.state.apply(HostEvent::TrustedClients(peers.into()));
            cx.notify();
        });
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            cx.run_until_parked();
            let bounds = cx.debug_bounds(selector).unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            cx.run_until_parked();
        };

        click(cx, "rename-1");
        cx.simulate_input(" x");
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |view, _| view.rename.is_none()));

        click(cx, "rename-1");
        for _ in 0.."laptop".len() {
            cx.simulate_keystrokes("backspace");
        }
        cx.simulate_keystrokes("enter");
        assert!(calls.1.borrow().is_empty());
        cx.simulate_input(" work ");
        cx.simulate_keystrokes("enter");
        assert_eq!(*calls.1.borrow(), [([2; 32], "work".to_owned())]);

        click(cx, "rename-0");
        cx.simulate_input(" 1");
        click(cx, "rename-save");
        assert_eq!(calls.1.borrow()[1], ([1; 32], "laptop 1".to_owned()));
        assert!(view.read_with(cx, |view, _| view.rename.is_none()));
    }

    #[gpui::test]
    fn devices_are_blocked_and_unblocked(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let calls = Calls::default();
        let backend = Box::new(calls.clone());
        let id = DeviceIdentity::generate().device_id();
        let (view, cx) =
            cx.add_window_view(|_, cx| HostView::new(store, Some(backend), id, "desk".into(), cx));
        view.update(cx, |view, cx| {
            let laptop = PeerInfo {
                name: "laptop".into(),
                public_key: [1; 32],
            };
            view.state.apply(HostEvent::TrustedClients(vec![laptop]));
            cx.notify();
        });
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let bounds = cx.debug_bounds(selector).unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            cx.run_until_parked();
        };
        cx.run_until_parked();
        assert!(cx.debug_bounds("unblock-0").is_none());
        click(cx, "block-0");
        assert_eq!(*calls.3.borrow(), ["block laptop"]);

        let sender = calls.4.borrow().clone().unwrap();
        let phone = BlockedClient {
            device_id: "phone-id".into(),
            name: "phone".into(),
            blocked_at: 0,
        };
        sender.send(vec![phone]).unwrap();
        cx.run_until_parked();
        click(cx, "unblock-0");
        assert_eq!(calls.3.borrow()[1], "unblock phone-id");
        sender.send(Vec::new()).unwrap();
        cx.run_until_parked();
        assert!(cx.debug_bounds("unblock-0").is_none());
    }

    /// The button needs a service state, which only these systems report.
    #[cfg(any(windows, target_os = "macos"))]
    #[gpui::test]
    fn remote_unlock_is_enabled_and_disabled_in_the_app(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let config = |auto_share| AppConfig {
            host_port: 9000,
            auto_share,
            close_to_tray: false,
            ..Default::default()
        };
        store.save_config(&config(true)).unwrap();
        let calls = Calls::default();
        let backend = Box::new(calls.clone());
        let id = DeviceIdentity::generate().device_id();
        let views = store.clone();
        let (view, cx) =
            cx.add_window_view(|_, cx| HostView::new(views, Some(backend), id, "desk".into(), cx));
        let tell = |cx: &mut gpui::VisualTestContext, event| {
            view.update(cx, |view, cx| view.host_event(event, cx));
        };
        let click = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            let bounds = cx.debug_bounds("remote-unlock").unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            cx.run_until_parked();
        };
        cx.run_until_parked();
        assert!(cx.debug_bounds("remote-unlock").is_none());

        tell(cx, HostEvent::Listening { port: 9000 });
        let service = |state| HostEvent::Service(Some(state));
        assert!(calls.0.borrow().is_empty());
        tell(cx, service(ServiceState::NotInstalled));
        click(cx);
        // Nothing more can be asked for until this is over.
        click(cx);
        assert_eq!(*calls.2.borrow(), [true]);
        assert_eq!(store.load_config().unwrap(), config(false));

        // Declined, so sharing goes on as before.
        tell(cx, HostEvent::Stopped);
        tell(cx, HostEvent::RemoteUnlockChanged(Err("canceled".into())));
        assert_eq!(*calls.0.borrow(), [Some(9000), Some(9000)]);
        assert_eq!(store.load_config().unwrap(), config(true));
        let error = view.read_with(cx, |view, _| view.state.error.clone());
        assert_eq!(error.as_deref(), Some("Remote unlock: canceled"));

        tell(cx, HostEvent::Listening { port: 9000 });
        click(cx);
        tell(cx, HostEvent::Stopped);
        tell(cx, HostEvent::RemoteUnlockChanged(Ok(())));
        tell(cx, service(ServiceState::Running));
        assert_eq!(calls.0.borrow().len(), 2);
        assert_eq!(store.load_config().unwrap(), config(false));

        click(cx);
        assert_eq!(*calls.2.borrow(), [true, true, false]);
        tell(cx, HostEvent::RemoteUnlockChanged(Err("canceled".into())));
        // Sharing was off already.
        assert_eq!(calls.0.borrow().len(), 2);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[gpui::test]
    fn an_outdated_service_is_updated_once_unasked_and_shares_instead_of_the_app(
        cx: &mut TestAppContext,
    ) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let config = AppConfig {
            auto_share: true,
            ..Default::default()
        };
        store.save_config(&config).unwrap();
        let views = store.clone();
        let calls = Calls::default();
        let backend = Box::new(calls.clone());
        let id = DeviceIdentity::generate().device_id();
        let (view, cx) =
            cx.add_window_view(|_, cx| HostView::new(store, Some(backend), id, "desk".into(), cx));
        let tell = |cx: &mut gpui::VisualTestContext, event| {
            view.update(cx, |view, cx| view.host_event(event, cx));
            cx.run_until_parked();
        };
        cx.run_until_parked();
        assert!(cx.debug_bounds("toggle-sharing").is_some());

        tell(cx, HostEvent::Service(Some(ServiceState::Running)));
        let shared = |cx: &gpui::VisualTestContext| {
            view.read_with(cx, |view, _| view.state.shared_by_service())
        };
        assert!(!shared(cx));
        tell(cx, HostEvent::Listening { port: 7890 });
        assert!(shared(cx));
        // The backend has connected to it unasked.
        assert!(calls.0.borrow().is_empty());
        assert!(cx.debug_bounds("update-service").is_none());

        tell(cx, HostEvent::ServiceOutdated);
        assert_eq!(*calls.2.borrow(), [true]);
        assert!(cx.debug_bounds("update-service").is_none());

        // Declined.
        tell(cx, HostEvent::RemoteUnlockChanged(Err("canceled".into())));
        assert_eq!(*calls.2.borrow(), [true]);
        assert!(view.read_with(cx, |view, _| view.state.error.is_none()));
        let update = cx.debug_bounds("update-service").unwrap();
        cx.simulate_click(update.center(), Modifiers::none());
        assert_eq!(*calls.2.borrow(), [true, true]);

        // This time the user asked.
        tell(cx, HostEvent::RemoteUnlockChanged(Err("canceled".into())));
        assert!(view.read_with(cx, |view, _| view.state.error.is_some()));
        tell(cx, HostEvent::RemoteUnlockChanged(Ok(())));
        assert!(cx.debug_bounds("update-service").is_none());
        assert!(calls.0.borrow().is_empty());

        let toggle = |cx: &mut gpui::VisualTestContext| {
            let bounds = cx.debug_bounds("toggle-sharing").unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            cx.run_until_parked();
        };
        toggle(cx);
        assert_eq!(*calls.0.borrow(), [None]);
        tell(cx, HostEvent::Stopped);
        // As the sidebar and the tray see it.
        assert!(!shared(cx));
        let label = view.read_with(cx, |view, _| view.state.status_label());
        assert_eq!(label, "Stopped");
        // Still the service's to share, whatever else is heard.
        tell(cx, HostEvent::Viewers(0));
        toggle(cx);
        assert_eq!(calls.0.borrow().len(), 2);
        tell(cx, HostEvent::Listening { port: 7890 });
        assert!(shared(cx));
        // The app must not start to share by itself once the service is removed.
        assert!(!views.load_config().unwrap().auto_share);
    }

    #[gpui::test]
    fn sharing_resumes_unless_it_was_stopped(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let config = |auto_share| AppConfig {
            host_port: 9000,
            auto_share,
            close_to_tray: false,
            ..Default::default()
        };
        store.save_config(&config(false)).unwrap();
        let open = |cx: &mut TestAppContext| {
            let calls = Calls::default();
            let backend = Box::new(calls.clone());
            let id = DeviceIdentity::generate().device_id();
            let store = store.clone();
            let view = cx.new(|cx| HostView::new(store, Some(backend), id, "desk".into(), cx));
            (view, calls.0)
        };

        let (view, calls) = open(cx);
        assert!(calls.borrow().is_empty());
        view.update(cx, |view, cx| view.toggle_sharing(cx));
        assert_eq!(*calls.borrow(), [Some(9000)]);
        assert_eq!(store.load_config().unwrap(), config(true));

        let (view, calls) = open(cx);
        // Also if the system would not say whether the service runs.
        view.update(cx, |view, cx| {
            view.host_event(HostEvent::Service(None), cx);
            view.host_event(HostEvent::Service(None), cx);
        });
        assert_eq!(*calls.borrow(), [Some(9000)]);
        view.update(cx, |view, cx| {
            assert_eq!(view.state.status, HostStatus::Starting);
            view.toggle_sharing(cx);
        });
        assert_eq!(*calls.borrow(), [Some(9000), None]);
        assert_eq!(store.load_config().unwrap(), config(false));
    }
}
