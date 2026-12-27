//! Sharing this device: status, pairing requests, trusted clients and what the OS still blocks.

use std::rc::Rc;
use std::time::Duration;

use gpui::{
    div, prelude::*, px, rgb, App, ClipboardItem, Context, Div, EventEmitter, FontWeight, Role,
    Stateful, Task, Window,
};
use iris_host::{cli, BlockedClient, FileAccess, SessionPermissions};
use iris_proto::auth::DeviceId;
use tokio::sync::mpsc;

use crate::host_windows::{HostWindow, WindowRequested};
use crate::icons;
use crate::integration::HostBackendBridge;
use crate::state::{AppConfig, HostEvent, HostPanelState, HostStatus, ServiceState, Store};
use crate::ui::{
    self, button, card, dot, icon, notice, overflow_menu, row, segment, segments, switch_row,
    theme, title_and_detail, ButtonKind, MenuItem,
};
use crate::views::devices::InlineEdit;

const PERMISSION_CHECK: Duration = Duration::from_secs(5);
/// How often to look for a virtual audio cable, which can be installed meanwhile.
#[cfg(any(windows, target_os = "macos"))]
const CABLE_CHECK: Duration = Duration::from_secs(15);
/// Whether this system has a service that can share instead of the app.
const HAS_SERVICE: bool = cfg!(any(windows, target_os = "macos"));
/// How long the page says that the device ID was copied.
const COPIED: Duration = Duration::from_millis(1500);
const MONOSPACE: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else {
    "Consolas"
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
    port: Option<InlineEdit<()>>,
    /// By public key.
    rename: Option<InlineEdit<[u8; 32]>>,
    /// Whether the list shows who is blocked instead of who is trusted.
    show_blocked: bool,
    /// Whether the device ID was copied just now.
    copied: bool,
    _copied: Task<()>,
    _events: Task<()>,
    _blocked: Task<()>,
    _permissions: Task<()>,
    /// Without a virtual audio cable, no client can send its microphone.
    lacks_cable: bool,
    _cable: Task<()>,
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
            backend.allow_camera_monitor(config.allow_camera_monitor);
            backend.subscribe(sender);
            if config.auto_share {
                state.starting();
                if !HAS_SERVICE {
                    backend.start(config.host_port);
                }
            }
        }
        Self {
            port: None,
            show_blocked: false,
            copied: false,
            _copied: Task::ready(()),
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
                        this.show_blocked &= !blocked.is_empty();
                        this.blocked = blocked;
                        cx.notify();
                    });
                    if update.is_err() {
                        return;
                    }
                }
            }),
            lacks_cable: false,
            #[cfg(not(any(windows, target_os = "macos")))]
            _cable: Task::ready(()),
            #[cfg(any(windows, target_os = "macos"))]
            _cable: cx.spawn(async move |this, cx| loop {
                let executor = cx.background_executor().clone();
                let found = executor.spawn(async { iris_host::has_virtual_device() });
                let lacks = !found.await;
                let update = this.update(cx, |this, cx| {
                    if std::mem::replace(&mut this.lacks_cable, lacks) != lacks {
                        cx.notify();
                    }
                });
                if update.is_err() {
                    return;
                }
                executor.timer(CABLE_CHECK).await;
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
            self.save_port(cx);
            if self.port.is_some() {
                return;
            }
            self.state.starting();
            self.config.auto_share = true;
            backend.start(self.config.host_port);
        } else {
            self.config.auto_share = false;
            backend.stop();
        }
        self.save_config();
        cx.notify();
    }

    /// The field stays if it does not hold a port.
    fn save_port(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = &self.port else {
            return;
        };
        match edit.text(cx).parse() {
            Ok(port) if port != 0 => {
                self.config.host_port = port;
                self.state.error = None;
                self.port = None;
                self.save_config();
            }
            _ => self.state.error = Some("The port must be a number from 1 to 65535".into()),
        }
        cx.notify();
    }

    fn cancel_port(&mut self, cx: &mut Context<Self>) {
        self.port = None;
        self.state.error = None;
        cx.notify();
    }

    fn copy_device_id(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.device_id.to_string()));
        self.copied = true;
        self._copied = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED).await;
            let _ = this.update(cx, |this, cx| {
                this.copied = false;
                cx.notify();
            });
        });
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
            allow_camera_monitor,
            ..
        } = self.config;
        // The settings page changes the rest.
        let saved = self.store.update_config(|config| {
            config.host_port = host_port;
            config.auto_share = auto_share;
            config.allow_camera_monitor = allow_camera_monitor;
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

    fn toggle_camera_monitor(&mut self, cx: &mut Context<Self>) {
        let allowed = !self.config.allow_camera_monitor;
        self.config.allow_camera_monitor = allowed;
        if let Some(backend) = &self.backend {
            backend.allow_camera_monitor(allowed);
        }
        self.save_config();
        cx.notify();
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
        let name = rename.text(cx);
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

    fn status(&self) -> String {
        let stopped = self.state.status == HostStatus::Stopped;
        if self.state.changing_unlock {
            "Waiting for an administrator…".into()
        } else if self.state.shared_by_service() {
            "Sharing via the Remote Unlock service".into()
        } else if self.service_runs() && stopped {
            "Paused".into()
        } else if self.backend.is_some() {
            self.state.status_label()
        } else {
            "Sharing is not available in this build".into()
        }
    }

    fn device_id(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let feedback = if self.copied {
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(13.))
                .text_color(rgb(theme::ONLINE))
                .child(icon(icons::CHECK, 16., theme::ONLINE))
                .child("Copied")
        } else {
            div().child(icon(icons::COPY, 16., theme::FAINT))
        };
        div()
            .id("device-id")
            .debug_selector(|| "device-id".into())
            .role(Role::Button)
            .aria_label("Copy device ID")
            .aria_description(self.device_id.to_string())
            .tab_index(0)
            .flex()
            .items_center()
            .gap_3()
            .px_2()
            .py_1()
            // Lines the text up with what is below.
            .ml(px(-9.))
            .rounded_md()
            .border_1()
            .border_color(rgb(theme::SURFACE))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::RAISED_HOVER)))
            .focus_visible(|style| style.border_color(rgb(0xFFFFFF)))
            .child(
                div()
                    .font_family(MONOSPACE)
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .whitespace_nowrap()
                    .child(self.device_id.to_string()),
            )
            .child(feedback)
            .on_click(cx.listener(|this, _, _, cx| this.copy_device_id(cx)))
    }

    fn sharing_items(&self, cx: &mut Context<Self>) -> Vec<MenuItem> {
        let sessions = self.state.sessions.iter().enumerate();
        // Remote users can click here, so what decides about them is in windows of its own.
        let mut items = Vec::from_iter(sessions.map(|(index, session)| {
            let shows = HostWindow::Session(session.session_id);
            let what = if session.camera_monitor {
                " (Camera & Mic)"
            } else {
                ""
            };
            let label = format!("Manage {}{what}", session.device_name);
            let manage = cx.listener(move |_, _, _, cx| cx.emit(WindowRequested(shows)));
            MenuItem::new(("manage", index), label, manage)
        }));
        let Some(service) = self.service.filter(|_| self.backend.is_some()) else {
            return items;
        };
        let enabled = !self.state.changing_unlock;
        let installed = service != ServiceState::NotInstalled;
        // After an update that was declined or failed.
        if installed && self.state.service_outdated {
            let update = cx.listener(|this, _, _, cx| this.set_remote_unlock(true, cx));
            let item = MenuItem::new("update-service", "Update Service", update);
            items.push(item.enabled(enabled));
        }
        let label = if installed {
            "Disable Remote Unlock"
        } else {
            "Enable Remote Unlock"
        };
        let toggle = cx.listener(move |this, _, _, cx| this.set_remote_unlock(!installed, cx));
        let toggle = MenuItem::new("remote-unlock", label, toggle).enabled(enabled);
        items.push(if installed { toggle.danger() } else { toggle });
        items
    }

    fn sharing_card(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let stopped = self.state.status == HostStatus::Stopped;
        let by_service = self.service_runs();
        let enabled = self.backend.is_some() && !self.state.changing_unlock;
        let (label, kind) = if stopped {
            ("Start sharing", ButtonKind::Primary)
        } else {
            ("Stop sharing", ButtonKind::Danger)
        };
        let port = if by_service {
            // shortcut: `install-service.ps1 -Port` can set another, ask the service if that matters.
            cli::Options::default().port
        } else {
            self.config.host_port
        };
        let mut details = format!("{}  ·  :{port}", self.status());
        if let Some(backend) = &self.backend {
            details += &match backend.file_access() {
                FileAccess::FullSystem => "  ·  Full file access".into(),
                FileAccess::Jailed(folder) => format!("  ·  Files in {}", folder.display()),
            };
        }
        let mut items = self.sharing_items(cx);
        // The port cannot change while sharing.
        if stopped && !by_service {
            let edit = cx.listener(|this, _, window, cx| {
                let port = this.config.host_port.to_string();
                let edit = InlineEdit::start((), "Port", &port, Self::save_port, window, cx);
                this.port = Some(edit);
                this.rename = None;
                cx.notify();
            });
            items.push(MenuItem::new("edit-port", "Edit port", edit));
        }
        let menu = (!items.is_empty()).then(|| {
            overflow_menu("sharing-menu", "this device", items, window, cx)
                .debug_selector(|| "sharing-menu".into())
        });
        let port = self.port.as_ref().filter(|_| stopped && !by_service);
        card()
            .child(
                row(true)
                    .py_5()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .gap_1()
                            .child(self.device_id(cx))
                            .child(
                                div()
                                    .max_w_full()
                                    .truncate()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(self.device_name.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .max_w_full()
                                    .items_center()
                                    .gap_2()
                                    .child(dot(status_color(&self.state)))
                                    .child(ui::muted(details).min_w_0().truncate()),
                            ),
                    )
                    .child(
                        button("toggle-sharing", label, kind, enabled)
                            .debug_selector(|| "toggle-sharing".into())
                            .h(px(40.))
                            .px_5()
                            .text_size(px(15.))
                            .when(enabled, |button| {
                                button.on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_sharing(cx);
                                }))
                            }),
                    )
                    .children(menu),
            )
            .children(port.map(|port| {
                row(false)
                    .child(div().flex_none().text_size(px(15.)).child("Port"))
                    .child(port.editor(Self::save_port, Self::cancel_port, cx))
            }))
            .children(self.backend.is_some().then(|| {
                switch_row(
                    "camera-monitor",
                    false,
                    "Allow camera & microphone monitoring",
                    self.config.allow_camera_monitor,
                )
                .debug_selector(|| "camera-monitor".into())
                .on_click(cx.listener(|this, _, _, cx| this.toggle_camera_monitor(cx)))
            }))
    }

    fn pairing_requests(&self, cx: &mut Context<Self>) -> Div {
        let requests = self.state.pending.iter().enumerate();
        card()
            .flex_none()
            .border_color(rgb(theme::WARNING))
            .children(requests.map(|(index, peer)| {
                let shows = HostWindow::Pairing(peer.public_key);
                let detail = format!("Wants to connect  ·  {}", peer.device_id());
                // In a window of its own for the same reason as the sessions.
                row(index == 0)
                    .child(title_and_detail(peer.name.clone(), detail))
                    .child(
                        button(("review", index), "Review", ButtonKind::Primary, true).on_click(
                            cx.listener(move |_, _, _, cx| {
                                cx.emit(WindowRequested(shows));
                            }),
                        ),
                    )
            }))
    }

    /// What keeps viewers from seeing or using this device.
    fn problems(&self) -> Option<Div> {
        let mut problems = missing_permissions();
        if self.service == Some(ServiceState::Stopped) {
            problems.push(("The Remote Unlock service is not running", None));
        }
        if problems.is_empty() {
            return None;
        }
        let problems = problems.into_iter().enumerate();
        let rows = problems.map(|(index, (text, grant))| {
            row(index == 0)
                .child(icon(icons::SHIELD_ALERT, 18., theme::WARNING))
                .child(div().flex_1().min_w_0().child(text))
                .children(grant.map(|grant| {
                    button(("grant", index), "Grant Access", ButtonKind::Warning, true)
                        .aria_description(text)
                        .on_click(move |_, _, cx| grant(cx))
                }))
        });
        Some(
            card()
                .flex_none()
                .border_color(rgb(0x6B4A12))
                .bg(rgb(0x221A0E))
                .children(rows),
        )
    }

    fn access_list(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let blocked = (!self.blocked.is_empty()).then_some(("blocked", "Blocked", true));
        let tabs = [("trusted", "Trusted", false)].into_iter().chain(blocked);
        let tabs = tabs.map(|(id, label, blocked)| {
            let count = if blocked {
                self.blocked.len()
            } else {
                self.state.trusted.len()
            };
            let selected = self.show_blocked == blocked;
            segment(id, label, Some(count), selected)
                .role(Role::Tab)
                .aria_selected(selected)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.show_blocked = blocked;
                    cx.notify();
                }))
        });
        let tabs = segments().children(tabs);
        let list = if self.show_blocked {
            self.blocked_clients(window, cx)
        } else {
            self.trusted_clients(window, cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap_3()
            .child(div().flex().child(tabs))
            .child(list)
    }

    fn trusted_clients(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        if self.state.trusted.is_empty() {
            return ui::empty("Devices you approve appear here.");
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
            let id = peer.device_id().to_string();
            let name = peer.name.clone();
            let rename = cx.listener(move |this, _, window, cx| {
                let edit = InlineEdit::start(key, "Name", &name, Self::save_name, window, cx);
                this.rename = Some(edit);
                this.port = None;
                cx.notify();
            });
            let revoke = cx.listener(move |this, _, _, _| {
                if let Some(backend) = &this.backend {
                    backend.revoke(key);
                }
            });
            let name = peer.name.clone();
            let block = cx.listener(move |this, _, _, _| this.block(key, name.clone()));
            let items = vec![
                MenuItem::new("rename", "Rename", rename),
                MenuItem::new("revoke", "Revoke", revoke).danger(),
                MenuItem::new("block", "Block", block).danger(),
            ];
            let menu = overflow_menu(format!("trusted-{id}"), &peer.name, items, window, cx)
                .debug_selector(|| format!("trusted-menu-{index}"));
            row(index == 0)
                .child(title_and_detail(peer.name.clone(), id))
                .child(menu)
        }))
    }

    fn blocked_clients(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        card().children(self.blocked.iter().enumerate().map(|(index, client)| {
            let id = client.device_id.clone();
            let unblock = cx.listener(move |this, _, _, _| {
                if let Some(backend) = &this.backend {
                    backend.unblock(id.clone());
                }
            });
            let items = vec![MenuItem::new("unblock", "Unblock", unblock)];
            let id = client.device_id.clone();
            let menu = overflow_menu(format!("blocked-{id}"), &client.name, items, window, cx)
                .debug_selector(|| format!("blocked-menu-{index}"));
            row(index == 0)
                .child(title_and_detail(client.name.clone(), id))
                .child(menu)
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

/// What Iris still needs, and how to ask the user for it.
type Problem = (&'static str, Option<fn(&mut App)>);

#[cfg(not(target_os = "macos"))]
fn missing_permissions() -> Vec<Problem> {
    Vec::new()
}

#[cfg(target_os = "macos")]
fn missing_permissions() -> Vec<Problem> {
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
    fn grant_accessibility(cx: &mut App) {
        // Also adds Iris to the list in the settings.
        iris_input_capture::request_accessibility_permission();
        cx.open_url(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
        );
    }
    let mut missing: Vec<Problem> = Vec::new();
    // SAFETY: no preconditions.
    if !unsafe { CGPreflightScreenCaptureAccess() } {
        missing.push((
            "Viewers cannot see this screen without Screen Recording",
            Some(grant_screen_recording),
        ));
    }
    if !iris_input_capture::accessibility_permission_granted() {
        missing.push((
            "Viewers cannot use the keyboard and pointer without Accessibility",
            Some(grant_accessibility),
        ));
    }
    missing
}

impl Render for HostView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sharing = self.sharing_card(window, cx);
        let access = self.access_list(window, cx);
        let pairing = (!self.state.pending.is_empty()).then(|| self.pairing_requests(cx));
        ui::page("Share this device")
            .children(self.state.error.clone().map(|e| notice(e, theme::DANGER)))
            .children(pairing)
            .children(self.problems())
            .child(sharing.flex_none())
            .children(self.lacks_cable.then(|| {
                let cable = if cfg!(target_os = "macos") {
                    "BlackHole"
                } else {
                    "VB-CABLE"
                };
                ui::muted(format!(
                    "Microphone passthrough is disabled because {cable} is not installed"
                ))
                .debug_selector(|| "cable-tip".into())
                .flex_none()
            }))
            .child(access)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{Modifiers, TestAppContext};
    use iris_proto::auth::DeviceIdentity;

    use super::*;
    use crate::state::PeerInfo;
    use crate::text_input::bind_keys;

    type Renames = Rc<RefCell<Vec<([u8; 32], String)>>>;

    type BlockedSender = Rc<RefCell<Option<mpsc::UnboundedSender<Vec<BlockedClient>>>>>;

    /// The port of each start, with `None` for each stop, the renames, the changes of remote
    /// unlock, who was revoked, blocked and unblocked and who may use the cameras, and where to send the list of blocked devices.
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
        fn revoke(&self, public_key: [u8; 32]) {
            self.3
                .borrow_mut()
                .push(format!("revoke {}", public_key[0]));
        }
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
        fn allow_camera_monitor(&self, allowed: bool) {
            self.3.borrow_mut().push(format!("cameras {allowed}"));
        }
    }

    #[gpui::test]
    fn the_cameras_are_allowed_from_the_next_start_on_too(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let calls = Calls::default();
        let id = DeviceIdentity::generate().device_id();
        for expected in [
            ["cameras false", "cameras true"],
            ["cameras true", "cameras false"],
        ] {
            let (backend, store) = (Box::new(calls.clone()), store.clone());
            let (_, cx) = cx.add_window_view(|_, cx| {
                HostView::new(store, Some(backend), id, "desk".into(), cx)
            });
            cx.run_until_parked();
            let switch = cx.debug_bounds("camera-monitor").unwrap().center();
            cx.simulate_click(switch, gpui::Modifiers::default());
            assert_eq!(calls.3.take(), expected);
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

        click(cx, "trusted-menu-1");
        click(cx, "rename");
        cx.simulate_input(" x");
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |view, _| view.rename.is_none()));

        click(cx, "trusted-menu-1");
        click(cx, "rename");
        for _ in 0.."laptop".len() {
            cx.simulate_keystrokes("backspace");
        }
        cx.simulate_keystrokes("enter");
        assert!(calls.1.borrow().is_empty());
        cx.simulate_input(" work ");
        cx.simulate_keystrokes("enter");
        assert_eq!(*calls.1.borrow(), [([2; 32], "work".to_owned())]);

        click(cx, "trusted-menu-0");
        click(cx, "rename");
        cx.simulate_input(" 1");
        click(cx, "edit-save");
        assert_eq!(calls.1.borrow()[1], ([1; 32], "laptop 1".to_owned()));
        assert!(view.read_with(cx, |view, _| view.rename.is_none()));
    }

    #[gpui::test]
    fn a_tip_says_that_the_virtual_cable_is_missing(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let id = DeviceIdentity::generate().device_id();
        let (view, cx) =
            cx.add_window_view(|_, cx| HostView::new(store, None, id, "desk".into(), cx));
        cx.run_until_parked();
        for lacks in [true, false] {
            view.update(cx, |view, cx| {
                view.lacks_cable = lacks;
                cx.notify();
            });
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("cable-tip").is_some(), lacks);
        }
    }

    #[gpui::test]
    fn devices_are_revoked_blocked_and_unblocked(cx: &mut TestAppContext) {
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
        calls.3.take();
        assert!(cx.debug_bounds("blocked").is_none());
        for item in ["revoke", "block"] {
            click(cx, "trusted-menu-0");
            click(cx, item);
            assert!(cx.debug_bounds("menu").is_none());
        }
        assert_eq!(*calls.3.borrow(), ["revoke 1", "block laptop"]);

        let sender = calls.4.borrow().clone().unwrap();
        let phone = BlockedClient {
            device_id: "phone-id".into(),
            name: "phone".into(),
            blocked_at: 0,
        };
        sender.send(vec![phone]).unwrap();
        cx.run_until_parked();
        click(cx, "blocked");
        click(cx, "blocked-menu-0");
        click(cx, "unblock");
        assert_eq!(calls.3.borrow()[2], "unblock phone-id");
        sender.send(Vec::new()).unwrap();
        cx.run_until_parked();
        assert!(cx.debug_bounds("blocked").is_none());
        assert!(cx.debug_bounds("trusted-menu-0").is_some());
    }

    #[gpui::test]
    fn the_device_id_is_copied_and_the_port_edited(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let calls = Calls::default();
        let backend = Box::new(calls.clone());
        let id = DeviceIdentity::generate().device_id();
        let views = store.clone();
        let shown = id.to_string();
        let (view, cx) =
            cx.add_window_view(|_, cx| HostView::new(views, Some(backend), id, "desk".into(), cx));
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            cx.run_until_parked();
            let bounds = cx.debug_bounds(selector).unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            cx.run_until_parked();
        };
        click(cx, "device-id");
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied, Some(shown));
        assert!(view.read_with(cx, |view, _| view.copied));
        cx.executor().advance_clock(COPIED);
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| !view.copied));

        click(cx, "sharing-menu");
        click(cx, "edit-port");
        cx.simulate_input("0");
        // 78900 is not a port, so neither of these takes it.
        cx.simulate_keystrokes("enter");
        click(cx, "toggle-sharing");
        assert!(calls.0.borrow().is_empty());
        assert!(view.read_with(cx, |view, _| view.state.error.is_some()));
        click(cx, "edit-cancel");
        click(cx, "sharing-menu");
        click(cx, "edit-port");
        cx.simulate_keystrokes("backspace");
        click(cx, "edit-save");
        assert_eq!(store.load_config().unwrap().host_port, 789);
        assert!(view.read_with(cx, |view, _| view.state.error.is_none()));

        // Without saving it first.
        click(cx, "sharing-menu");
        click(cx, "edit-port");
        cx.simulate_input("1");
        click(cx, "toggle-sharing");
        assert_eq!(*calls.0.borrow(), [Some(7891)]);
        view.update(cx, |view, cx| {
            view.host_event(HostEvent::Listening { port: 7891 }, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sharing-menu").is_none());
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
            for selector in ["sharing-menu", "remote-unlock"] {
                let bounds = cx.debug_bounds(selector).unwrap();
                cx.simulate_click(bounds.center(), Modifiers::none());
                cx.run_until_parked();
            }
            // One that cannot be chosen leaves the menu open.
            cx.simulate_keystrokes("escape");
        };

        tell(cx, HostEvent::Listening { port: 9000 });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sharing-menu").is_none());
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
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let bounds = cx.debug_bounds(selector).unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            cx.run_until_parked();
        };
        let offers_update = |cx: &mut gpui::VisualTestContext| {
            click(cx, "sharing-menu");
            let offered = cx.debug_bounds("update-service").is_some();
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            offered
        };

        tell(cx, HostEvent::Service(Some(ServiceState::Running)));
        let shared = |cx: &gpui::VisualTestContext| {
            view.read_with(cx, |view, _| view.state.shared_by_service())
        };
        assert!(!shared(cx));
        tell(cx, HostEvent::Listening { port: 7890 });
        assert!(shared(cx));
        // The backend has connected to it unasked.
        assert!(calls.0.borrow().is_empty());
        assert!(!offers_update(cx));

        tell(cx, HostEvent::ServiceOutdated);
        assert_eq!(*calls.2.borrow(), [true]);

        // Declined.
        tell(cx, HostEvent::RemoteUnlockChanged(Err("canceled".into())));
        assert_eq!(*calls.2.borrow(), [true]);
        assert!(view.read_with(cx, |view, _| view.state.error.is_none()));
        assert!(offers_update(cx));
        click(cx, "sharing-menu");
        click(cx, "update-service");
        assert_eq!(*calls.2.borrow(), [true, true]);

        // This time the user asked.
        tell(cx, HostEvent::RemoteUnlockChanged(Err("canceled".into())));
        assert!(view.read_with(cx, |view, _| view.state.error.is_some()));
        tell(cx, HostEvent::RemoteUnlockChanged(Ok(())));
        assert!(!offers_update(cx));
        assert!(calls.0.borrow().is_empty());

        let toggle = |cx: &mut gpui::VisualTestContext| click(cx, "toggle-sharing");
        toggle(cx);
        assert_eq!(*calls.0.borrow(), [None]);
        tell(cx, HostEvent::Stopped);
        // As the sidebar and the tray see it.
        assert!(!shared(cx));
        let label = view.read_with(cx, |view, _| view.state.status_label());
        assert_eq!(label, "Not sharing");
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
