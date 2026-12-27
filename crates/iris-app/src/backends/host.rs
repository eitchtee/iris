//! Shares this device through `iris-host`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use iris_host::control_ipc::{AppMessage, ControlIpcClient, PendingPairing, ServiceMessage};
use iris_host::protected_windows::protected_windows;
use iris_host::trust::TrustStore;
use iris_host::{
    cli, self_install, BlockedClient, FileAccess, HostConfig, HostError, HostHandle, HostServer,
    HostSessionEvent, PairingPrompt, SessionPermissions,
};
use iris_proto::auth::DeviceId;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, watch, Notify};
use tokio::time::{interval, sleep, timeout};

use crate::integration::HostBackendBridge;
use crate::state::{HostEvent, PeerInfo, ServiceState};

/// How often viewers, pairings and withdrawn requests are checked.
const TICK: Duration = Duration::from_millis(500);
/// How often the service is looked for. It stops sharing 1.5 s after it has lost the app.
const RECONNECT: Duration = Duration::from_secs(1);
/// Another program may have the port of a service that crashed, and say nothing.
const GREETING_TIMEOUT: Duration = Duration::from_secs(5);

const NOT_PAUSED_BY_SERVICE: &str = "This version of the Remote Unlock Service cannot stop \
    sharing. Update or disable it in the menu under Share.";

const NO_MONITOR_IN_SERVICE: &str = "This version of the Remote Unlock Service has no camera and \
    microphone monitoring. Update it in the menu under Share.";

const NOT_REVOKED_BY_SERVICE: &str = "This device was revoked in the app, but the Remote Unlock \
    Service did not confirm it and may still let the device connect. To revoke it there too, \
    disable Remote Unlock and enable it again.";

const NOT_BLOCKED_BY_SERVICE: &str = "This device was blocked in the app, but the Remote Unlock \
    Service did not confirm it and may still let the device connect. To block it there too, \
    disable Remote Unlock and enable it again.";
const NOT_UNBLOCKED_BY_SERVICE: &str = "This device was unblocked in the app, but the Remote \
    Unlock Service did not confirm it and may still refuse the device. To unblock it there too, \
    disable Remote Unlock and enable it again.";

/// `None` when the system would not say.
type ServiceQuery = fn() -> Option<ServiceState>;

pub struct HostSettings {
    /// The app's own directory, so that the host has the identity the UI shows.
    pub data_dir: PathBuf,
    /// Where the service for remote unlock keeps its own, if this system can have one.
    pub service_dir: Option<PathBuf>,
    pub files: FileAccess,
    /// Hosts on a loopback address are not announced on the network.
    pub ip: IpAddr,
}

enum Command {
    Subscribe(UnboundedSender<HostEvent>),
    Start(u16),
    Stop,
    Decide([u8; 32], bool),
    Revoke([u8; 32]),
    SubscribeBlocked(UnboundedSender<Vec<BlockedClient>>),
    Block([u8; 32], String),
    /// By device ID.
    Unblock(String),
    Rename([u8; 32], String),
    SetPermissions(u64, SessionPermissions),
    Disconnect(u64),
    AllowCameraMonitor(bool),
    SetRemoteUnlock(bool),
}

/// Hands every call to a task that owns the host.
pub struct HostBridge {
    commands: UnboundedSender<Command>,
    files: FileAccess,
}

impl HostBridge {
    pub fn new(runtime: &Handle, settings: HostSettings) -> Self {
        Self::with_service_query(runtime, settings, service::query)
    }

    fn with_service_query(
        runtime: &Handle,
        settings: HostSettings,
        query_service: ServiceQuery,
    ) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let files = settings.files.clone();
        runtime.spawn(run(settings, receiver, query_service));
        Self { commands, files }
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

impl HostBackendBridge for HostBridge {
    fn file_access(&self) -> &FileAccess {
        &self.files
    }

    fn subscribe(&self, events: UnboundedSender<HostEvent>) {
        self.send(Command::Subscribe(events));
    }

    fn start(&self, port: u16) {
        self.send(Command::Start(port));
    }

    fn stop(&self) {
        self.send(Command::Stop);
    }

    fn decide_pairing(&self, public_key: [u8; 32], accepted: bool) {
        self.send(Command::Decide(public_key, accepted));
    }

    fn revoke(&self, public_key: [u8; 32]) {
        self.send(Command::Revoke(public_key));
    }

    fn subscribe_blocked(&self, blocked: UnboundedSender<Vec<BlockedClient>>) {
        self.send(Command::SubscribeBlocked(blocked));
    }

    fn block(&self, public_key: [u8; 32], name: String) {
        self.send(Command::Block(public_key, name));
    }

    fn unblock(&self, device_id: String) {
        self.send(Command::Unblock(device_id));
    }

    fn rename(&self, public_key: [u8; 32], label: String) {
        self.send(Command::Rename(public_key, label));
    }

    fn set_session_permissions(&self, session_id: u64, permissions: SessionPermissions) {
        self.send(Command::SetPermissions(session_id, permissions));
    }

    fn disconnect_session(&self, session_id: u64) {
        self.send(Command::Disconnect(session_id));
    }

    fn allow_camera_monitor(&self, allowed: bool) {
        self.send(Command::AllowCameraMonitor(allowed));
    }

    fn set_remote_unlock(&self, enabled: bool) {
        self.send(Command::SetRemoteUnlock(enabled));
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod service {
    use crate::state::ServiceState;

    pub fn query() -> Option<ServiceState> {
        Some(ServiceState::NotInstalled)
    }
}

/// Follows the service that `iris_host::self_install` installs.
#[cfg(any(windows, target_os = "macos"))]
mod service {
    use std::sync::Arc;
    use std::time::Duration;

    use iris_host::self_install;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::Notify;
    use tokio::task::spawn_blocking;
    use tokio::time::interval;

    use crate::state::{HostEvent, ServiceState};

    const CHECK: Duration = Duration::from_secs(10);
    /// For a service that was just installed to start.
    const STARTUP: Duration = Duration::from_secs(1);

    pub async fn watch(events: UnboundedSender<HostEvent>, changed: Arc<Notify>) {
        let mut last = None;
        let mut told = false;
        let mut compared = false;
        let mut checks = interval(CHECK);
        loop {
            tokio::select! {
                _ = checks.tick() => {}
                () = changed.notified() => checks.reset_after(STARTUP),
                () = events.closed() => return,
            }
            let state = spawn_blocking(query).await.ok().flatten();
            // The app waits for the first answer, even if the system would not say.
            if !told || (state.is_some() && state != last) {
                told = true;
                last = state;
                let _ = events.send(HostEvent::Service(state));
            }
            let installed = matches!(state, Some(ServiceState::Running | ServiceState::Stopped));
            if installed && !compared {
                compared = true;
                let outdated = spawn_blocking(self_install::installed_service_needs_update);
                if outdated.await.unwrap_or(false) {
                    let _ = events.send(HostEvent::ServiceOutdated);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub fn query() -> Option<ServiceState> {
        self_install::status().ok()
    }

    #[cfg(windows)]
    pub fn query() -> Option<ServiceState> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let output = std::process::Command::new("sc.exe")
            .args(["query", "IrisHostService"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        parse(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
        )
    }

    /// `None` when Windows would not say.
    #[cfg(windows)]
    fn parse(code: Option<i32>, output: &str) -> Option<ServiceState> {
        const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

        match code {
            // Windows translates the labels, but not the names of the states.
            Some(0) if output.contains("RUNNING") => Some(ServiceState::Running),
            Some(0) => Some(ServiceState::Stopped),
            Some(ERROR_SERVICE_DOES_NOT_EXIST) => Some(ServiceState::NotInstalled),
            _ => None,
        }
    }

    #[cfg(all(test, windows))]
    mod tests {
        use super::*;

        #[test]
        fn service_state_comes_from_sc() {
            let output = |state| {
                format!(
                    "SERVICE_NAME: IrisHostService\r\n        TYPE  : 10  WIN32_OWN_PROCESS\r\n        \
                     ESTADO  : {state}\r\n        WIN32_EXIT_CODE  : 0  (0x0)\r\n"
                )
            };
            assert_eq!(
                parse(Some(0), &output("4  RUNNING")),
                Some(ServiceState::Running)
            );
            for state in ["1  STOPPED", "2  START_PENDING"] {
                assert_eq!(parse(Some(0), &output(state)), Some(ServiceState::Stopped));
            }
            assert_eq!(parse(Some(1060), ""), Some(ServiceState::NotInstalled));
            // Access denied.
            assert_eq!(parse(Some(5), ""), None);
        }
    }
}

/// Connects to the service whenever it runs, and tells it which windows remote users must not
/// touch. Passes on what it says, and `None` when it has gone.
async fn follow_service(
    dir: PathBuf,
    heard: UnboundedSender<Option<ServiceMessage>>,
    mut orders: UnboundedReceiver<AppMessage>,
) {
    let mut windows = protected_windows();
    loop {
        if let Ok(service) = ControlIpcClient::connect(&dir).await {
            // Meant for an earlier connection.
            while orders.try_recv().is_ok() {}
            windows.mark_changed();
            talk(service, &heard, &mut orders, &mut windows).await;
            let _ = heard.send(None);
        }
        tokio::select! {
            () = sleep(RECONNECT) => {}
            () = heard.closed() => return,
        }
    }
}

/// Returns when the connection or the app ends.
async fn talk(
    mut service: ControlIpcClient,
    heard: &UnboundedSender<Option<ServiceMessage>>,
    orders: &mut UnboundedReceiver<AppMessage>,
    windows: &mut watch::Receiver<Vec<usize>>,
) -> Option<()> {
    let greeting = timeout(GREETING_TIMEOUT, service.receive()).await;
    heard.send(Some(greeting.ok()??)).ok()?;
    let mut told: Vec<usize> = Vec::new();
    loop {
        tokio::select! {
            changed = windows.changed() => {
                changed.ok()?;
                let now = windows.borrow_and_update().clone();
                for &handle in now.iter().filter(|id| !told.contains(id)) {
                    let message = AppMessage::RegisterProtectedWindow { handle };
                    service.send(&message).await.ok()?;
                }
                for &handle in told.iter().filter(|id| !now.contains(id)) {
                    let message = AppMessage::UnregisterProtectedWindow { handle };
                    service.send(&message).await.ok()?;
                }
                told = now;
            }
            message = service.receive() => heard.send(Some(message?)).ok()?,
            order = orders.recv() => service.send(&order?).await.ok()?,
        }
    }
}

struct Sharing {
    settings: HostSettings,
    pairing: mpsc::Sender<PairingPrompt>,
    sessions: UnboundedSender<HostSessionEvent>,
    events: Option<UnboundedSender<HostEvent>>,
    /// Tells the watch of the service to look now.
    service_changed: Arc<Notify>,
    host: Option<HostHandle>,
    /// Requests the user has not answered. Dropping one declines it.
    waiting: HashMap<[u8; 32], oneshot::Sender<bool>>,
    /// Where [`follow_service`] sends what it hears.
    heard: UnboundedSender<Option<ServiceMessage>>,
    service: UnboundedSender<AppMessage>,
    query_service: ServiceQuery,
    service_connected: bool,
    /// Whether the connected service shares only while an app wants it to.
    service_pausable: bool,
    /// Whether the connected service can let clients use the cameras and the microphone.
    service_has_monitor: bool,
    /// Whether clients may, which the service is told whenever it connects.
    camera_monitor: bool,
    /// The user has stopped sharing, which the service is told whenever it connects.
    paused: bool,
    /// IDs of devices that the service was told to revoke, block or unblock and has not answered
    /// for, and what to warn of if it doesn't.
    unconfirmed: Vec<(String, &'static str)>,
    service_sessions: Vec<u64>,
    /// As `waiting`, but asked by the service.
    service_waiting: HashMap<[u8; 32], PendingPairing>,
    viewers: usize,
    /// As last reported.
    trusted: Option<Vec<PeerInfo>>,
    blocked_events: Option<UnboundedSender<Vec<BlockedClient>>>,
    /// As last reported.
    blocked: Option<Vec<BlockedClient>>,
}

async fn run(
    settings: HostSettings,
    mut commands: UnboundedReceiver<Command>,
    query_service: ServiceQuery,
) {
    let (pairing, mut prompts) = mpsc::channel(8);
    let (sessions, mut session_events) = mpsc::unbounded_channel();
    let (heard, mut from_service) = mpsc::unbounded_channel();
    // Goes nowhere until the service is followed.
    let (service, _) = mpsc::unbounded_channel();
    let mut sharing = Sharing {
        heard,
        service,
        query_service,
        service_connected: false,
        service_pausable: false,
        service_has_monitor: false,
        camera_monitor: false,
        paused: false,
        unconfirmed: Vec::new(),
        service_sessions: Vec::new(),
        service_waiting: HashMap::new(),
        settings,
        pairing,
        sessions,
        events: None,
        service_changed: Arc::default(),
        host: None,
        waiting: HashMap::new(),
        viewers: 0,
        trusted: None,
        blocked_events: None,
        blocked: None,
    };
    let mut tick = interval(TICK);
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(command) => sharing.command(command).await,
                None => return,
            },
            Some(prompt) = prompts.recv() => sharing.ask(prompt),
            Some(event) = session_events.recv() => sharing.emit(match event {
                HostSessionEvent::Connected(session) => HostEvent::SessionStarted(session),
                HostSessionEvent::Disconnected(id) => HostEvent::SessionEnded(id),
            }),
            Some(message) = from_service.recv() => {
                if matches!(message, Some(ServiceMessage::Snapshot { .. })) {
                    // The service shares instead.
                    sharing.stop().await;
                }
                sharing.hear(message);
            }
            _ = tick.tick(), if sharing.host.is_some() => sharing.refresh(),
        }
    }
}

impl Sharing {
    fn emit(&self, event: HostEvent) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }

    async fn command(&mut self, command: Command) {
        match command {
            Command::Subscribe(events) => {
                #[cfg(any(windows, target_os = "macos"))]
                tokio::spawn(service::watch(events.clone(), self.service_changed.clone()));
                self.events = Some(events);
                if let Some(dir) = self.settings.service_dir.clone() {
                    let (service, orders) = mpsc::unbounded_channel();
                    self.service = service;
                    tokio::spawn(follow_service(dir, self.heard.clone(), orders));
                }
                self.trusted = None;
                self.report_trusted();
            }
            Command::Start(port) => {
                self.stop().await;
                self.paused = false;
                if self.service_connected {
                    self.share_by_service();
                } else if !self.service_runs().await {
                    self.start(port).await;
                }
            }
            Command::Stop => {
                self.stop().await;
                self.paused = true;
                if self.service_connected {
                    self.share_by_service();
                } else {
                    self.emit(HostEvent::Stopped);
                }
            }
            Command::Decide(key, accepted) => {
                if let Some(responder) = self.waiting.remove(&key) {
                    let _ = responder.send(accepted);
                } else if let Some(request) = self.service_waiting.remove(&key) {
                    let request_id = request.request_id;
                    let _ = self.service.send(AppMessage::RespondPairing {
                        request_id,
                        accepted,
                    });
                    if accepted {
                        self.trust_too(&request);
                    }
                }
            }
            Command::Revoke(key) => {
                let id = DeviceId::from_public_key(&key).to_string();
                let revoked = match &self.host {
                    Some(host) => host.revoke(&id),
                    None => self.with_trust(|trust| trust.remove_trusted(&id)),
                };
                if let Err(error) = revoked {
                    self.emit(HostEvent::Error(format!(
                        "Could not revoke this device: {error}"
                    )));
                }
                self.report_trusted();
                let message = AppMessage::RevokeClient {
                    device_id: id.clone(),
                };
                self.tell_service(message, id, NOT_REVOKED_BY_SERVICE);
            }
            Command::SubscribeBlocked(events) => {
                self.blocked_events = Some(events);
                self.blocked = None;
            }
            Command::Block(key, name) => {
                let id = DeviceId::from_public_key(&key).to_string();
                let blocked = match &self.host {
                    Some(host) => host.block_client(&id, Some(name.clone())),
                    None => self.with_trust(|trust| trust.block(&id, Some(name.clone()))),
                };
                if let Err(error) = blocked {
                    self.emit(HostEvent::Error(format!(
                        "Could not block this device: {error}"
                    )));
                }
                self.report_trusted();
                let message = AppMessage::BlockClient {
                    device_id: id.clone(),
                    name,
                };
                self.tell_service(message, id, NOT_BLOCKED_BY_SERVICE);
            }
            Command::Unblock(id) => {
                if let Err(error) = self.with_trust(|trust| trust.unblock(&id)) {
                    self.emit(HostEvent::Error(format!(
                        "Could not unblock this device: {error}"
                    )));
                }
                self.report_trusted();
                let message = AppMessage::UnblockClient {
                    device_id: id.clone(),
                };
                self.tell_service(message, id, NOT_UNBLOCKED_BY_SERVICE);
            }
            Command::Rename(key, label) => {
                if let Err(error) = self.with_trust(|trust| trust.rename_trusted(&key, &label)) {
                    self.emit(HostEvent::Error(format!(
                        "Could not rename this device: {error}"
                    )));
                }
                self.report_trusted();
                let _ = self.service.send(AppMessage::RenameClient {
                    device_id: DeviceId::from_public_key(&key).to_string(),
                    name: label,
                });
            }
            Command::SetPermissions(session_id, permissions)
                if self.service_sessions.contains(&session_id) =>
            {
                let _ = self.service.send(AppMessage::SetSessionPermissions {
                    session_id,
                    permissions,
                });
            }
            Command::SetPermissions(id, permissions) => {
                if let Some(host) = &self.host {
                    host.set_session_permissions(id, permissions);
                }
            }
            Command::Disconnect(session_id) if self.service_sessions.contains(&session_id) => {
                let _ = self
                    .service
                    .send(AppMessage::DisconnectSession { session_id });
            }
            Command::Disconnect(id) => {
                if let Some(host) = &self.host {
                    host.disconnect_session(id);
                }
            }
            Command::AllowCameraMonitor(allowed) => {
                self.camera_monitor = allowed;
                if let Some(host) = &self.host {
                    host.allow_camera_monitor(allowed);
                }
                self.tell_camera_monitor();
            }
            Command::SetRemoteUnlock(enabled) => {
                // An update leaves the service as it is until it is replaced.
                if enabled && !self.service_connected {
                    self.stop().await;
                    self.paused = false;
                    self.emit(HostEvent::Stopped);
                }
                self.change_remote_unlock(enabled);
            }
        }
    }

    /// Makes the connected service share or not, as the user wants. It answers.
    fn share_by_service(&self) {
        if self.service_pausable {
            let enabled = !self.paused;
            let _ = self.service.send(AppMessage::SetSharing { enabled });
        } else if self.paused {
            self.emit(HostEvent::Error(NOT_PAUSED_BY_SERVICE.into()));
        } else {
            self.service_shares(true);
        }
    }

    fn tell_camera_monitor(&self) {
        let allowed = self.camera_monitor;
        if self.service_has_monitor {
            let message = AppMessage::AllowCameraMonitor { allowed };
            let _ = self.service.send(message);
        } else if self.service_connected && allowed {
            self.emit(HostEvent::Error(NO_MONITOR_IN_SERVICE.into()));
        }
    }

    fn service_shares(&self, enabled: bool) {
        self.emit(if enabled {
            // shortcut: `install-service.ps1 -Port` can set another, ask the service if that matters.
            let port = cli::Options::default().port;
            HostEvent::Listening { port }
        } else {
            HostEvent::Stopped
        });
    }

    /// Whether the service has the port, though the app is not connected to it yet.
    async fn service_runs(&self) -> bool {
        let query = self.query_service;
        self.settings.service_dir.is_some()
            && tokio::task::spawn_blocking(query).await.ok().flatten()
                == Some(ServiceState::Running)
    }

    async fn start(&mut self, port: u16) {
        let settings = &self.settings;
        let mut config = HostConfig::new(settings.data_dir.clone(), self.pairing.clone());
        config.files = settings.files.clone();
        config.sessions = Some(self.sessions.clone());
        config.allow_camera_monitor = self.camera_monitor;
        config.bind_addr = (settings.ip, port).into();
        match HostServer::start(config).await {
            Ok(host) => {
                let port = host.status().bind_addr.port();
                self.host = Some(host);
                self.emit(HostEvent::Listening { port });
            }
            Err(error) => self.emit(HostEvent::Failed(format!("Could not share: {error}"))),
        }
    }

    /// Shows `warning` if the service may not do what `message` says about the device, also once it
    /// starts again.
    fn tell_service(&mut self, message: AppMessage, device_id: String, warning: &'static str) {
        if self.service_connected {
            self.unconfirmed.push((device_id, warning));
            let _ = self.service.send(message);
        } else if let Some(events) = self
            .events
            .clone()
            .filter(|_| self.settings.service_dir.is_some())
        {
            let query = self.query_service;
            // Asking the system takes a moment.
            tokio::task::spawn_blocking(move || {
                if query() != Some(ServiceState::NotInstalled) {
                    let _ = events.send(HostEvent::Error(warning.into()));
                }
            });
        }
    }

    /// The service has done what `warning` is about, or failed to.
    fn confirmed(&mut self, device_id: String, warning: &'static str, error: Option<String>) {
        let order = (device_id, warning);
        // Another app may have asked.
        let Some(index) = self.unconfirmed.iter().position(|o| *o == order) else {
            return;
        };
        self.unconfirmed.swap_remove(index);
        if let Some(error) = error {
            self.emit(HostEvent::Error(format!("{warning} ({error})")));
        }
    }

    /// Waits for the administrator prompt on another thread, so that other commands go on.
    fn change_remote_unlock(&self, enabled: bool) {
        let data_dir = self.settings.data_dir.clone();
        let service_changed = self.service_changed.clone();
        let events = self.events.clone();
        tokio::spawn(async move {
            let change = tokio::task::spawn_blocking(move || {
                if enabled {
                    self_install::prompt_install_remote_unlock(&data_dir)
                } else {
                    self_install::prompt_uninstall_remote_unlock()
                }
            });
            let result = change.await.unwrap_or_else(|error| Err(error.to_string()));
            service_changed.notify_one();
            if let Some(events) = events {
                let _ = events.send(HostEvent::RemoteUnlockChanged(result));
            }
        });
    }

    async fn stop(&mut self) {
        for (public_key, _) in std::mem::take(&mut self.waiting) {
            self.emit(HostEvent::PairingCancelled { public_key });
        }
        self.viewers = 0;
        if let Some(host) = self.host.take() {
            host.shutdown().await;
        }
    }

    fn ask(&mut self, prompt: PairingPrompt) {
        // Its host has stopped or its client has left meanwhile.
        if prompt.responder.is_closed() {
            return;
        }
        self.waiting.insert(prompt.public_key, prompt.responder);
        self.emit(HostEvent::PairingRequested(PeerInfo {
            name: prompt.device_name,
            public_key: prompt.public_key,
        }));
    }

    fn hear(&mut self, message: Option<ServiceMessage>) {
        match message {
            Some(ServiceMessage::Snapshot {
                sessions,
                pending_pairings,
                sharing_enabled,
                camera_monitor,
            }) => {
                self.service_connected = true;
                self.service_has_monitor = camera_monitor.is_some();
                self.tell_camera_monitor();
                self.service_pausable = sharing_enabled.is_some();
                if self.service_pausable {
                    self.share_by_service();
                } else {
                    self.service_shares(true);
                }
                for session in sessions {
                    self.hear(Some(ServiceMessage::SessionConnected(session)));
                }
                for request in pending_pairings {
                    self.hear(Some(ServiceMessage::PairingRequested(request)));
                }
            }
            Some(ServiceMessage::SharingChanged { enabled }) => {
                // Another app may have asked.
                self.paused = !enabled;
                self.service_shares(enabled);
            }
            Some(ServiceMessage::SessionConnected(session)) => {
                self.service_sessions.push(session.session_id);
                self.emit(HostEvent::SessionStarted(session));
            }
            Some(ServiceMessage::SessionDisconnected { session_id }) => {
                self.service_sessions.retain(|id| *id != session_id);
                self.emit(HostEvent::SessionEnded(session_id));
            }
            Some(ServiceMessage::PairingRequested(request)) => {
                let public_key = request.public_key;
                self.emit(HostEvent::PairingRequested(PeerInfo {
                    name: request.device_name.clone(),
                    public_key,
                }));
                self.service_waiting.insert(public_key, request);
            }
            // The device may have asked again since.
            Some(ServiceMessage::PairingCancelled { request_id }) => {
                let mut waiting = self.service_waiting.iter();
                let asked = waiting.find(|(_, request)| request.request_id == request_id);
                if let Some(public_key) = asked.map(|(key, _)| *key) {
                    self.service_waiting.remove(&public_key);
                    self.emit(HostEvent::PairingCancelled { public_key });
                }
            }
            Some(ServiceMessage::ClientRevoked { device_id, error }) => {
                self.confirmed(device_id, NOT_REVOKED_BY_SERVICE, error);
            }
            Some(ServiceMessage::ClientBlocked { device_id, error }) => {
                self.confirmed(device_id, NOT_BLOCKED_BY_SERVICE, error);
            }
            Some(ServiceMessage::ClientUnblocked { device_id, error }) => {
                self.confirmed(device_id, NOT_UNBLOCKED_BY_SERVICE, error);
            }
            None => {
                // Another program may have answered instead, while the app shares.
                self.service_has_monitor = false;
                if std::mem::take(&mut self.service_connected) {
                    self.service_shares(false);
                }
                for (_, warning) in std::mem::take(&mut self.unconfirmed) {
                    self.emit(HostEvent::Error(warning.into()));
                }
                for id in std::mem::take(&mut self.service_sessions) {
                    self.emit(HostEvent::SessionEnded(id));
                }
                for (public_key, _) in std::mem::take(&mut self.service_waiting) {
                    self.emit(HostEvent::PairingCancelled { public_key });
                }
            }
        }
    }

    /// The service has its own list, which the app cannot read and replaces with this one when it
    /// updates the service.
    fn trust_too(&mut self, request: &PendingPairing) {
        let (key, name) = (&request.public_key, &request.device_name);
        if let Err(error) = self.with_trust(|trust| trust.add_trusted(key, name)) {
            self.emit(HostEvent::Error(format!(
                "Could not save this device: {error}"
            )));
        }
        self.report_trusted();
    }

    /// The host does not announce changes, so this looks for them.
    fn refresh(&mut self) {
        let withdrawn: Vec<_> = self
            .waiting
            .extract_if(|_, responder| responder.is_closed())
            .collect();
        for (public_key, _) in withdrawn {
            self.emit(HostEvent::PairingCancelled { public_key });
        }
        let viewers = self
            .host
            .as_ref()
            .map_or(0, |host| host.status().connected_clients);
        if viewers != self.viewers {
            self.viewers = viewers;
            self.emit(HostEvent::Viewers(viewers));
        }
        self.report_trusted();
    }

    fn with_trust<T>(
        &self,
        action: impl FnOnce(&TrustStore) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        match &self.host {
            Some(host) => action(host.trust()),
            None => action(&TrustStore::load(&self.settings.data_dir)?),
        }
    }

    fn report_trusted(&mut self) {
        let lists = self.with_trust(|trust| Ok((trust.list_trusted(), trust.list_blocked())));
        let (trusted, blocked) = match lists {
            Ok(lists) => lists,
            Err(error) => {
                return self.emit(HostEvent::Error(format!(
                    "Could not load trusted devices: {error}"
                )))
            }
        };
        let trusted: Vec<_> = trusted
            .into_iter()
            .filter_map(|client| {
                Some(PeerInfo {
                    public_key: client.public_key()?,
                    name: client.label,
                })
            })
            .collect();
        if self.trusted.as_ref() != Some(&trusted) {
            self.trusted = Some(trusted.clone());
            self.emit(HostEvent::TrustedClients(trusted));
        }
        if self.blocked.as_ref() != Some(&blocked) {
            self.blocked = Some(blocked.clone());
            if let Some(events) = &self.blocked_events {
                let _ = events.send(blocked);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use iris_host::StubBackend;

    use super::*;

    /// Skips to the next error.
    async fn error(events: &mut UnboundedReceiver<HostEvent>) -> String {
        let wait = async {
            loop {
                if let HostEvent::Error(error) = events.recv().await.unwrap() {
                    return error;
                }
            }
        };
        timeout(Duration::from_secs(10), wait).await.unwrap()
    }

    fn follow(
        dir: &std::path::Path,
        query: ServiceQuery,
    ) -> (HostBridge, UnboundedReceiver<HostEvent>) {
        let settings = HostSettings {
            data_dir: dir.join("app"),
            service_dir: Some(dir.join("service")),
            files: FileAccess::Jailed(dir.into()),
            ip: Ipv4Addr::LOCALHOST.into(),
        };
        let bridge = HostBridge::with_service_query(&Handle::current(), settings, query);
        let (sender, events) = mpsc::unbounded_channel();
        bridge.subscribe(sender);
        (bridge, events)
    }

    #[tokio::test]
    async fn revoking_warns_if_a_service_cannot_be_told() {
        let dir = tempfile::tempdir().unwrap();
        for query in [
            (|| Some(ServiceState::Running)) as ServiceQuery,
            // It would trust the device once it starts.
            || Some(ServiceState::Stopped),
            || None,
        ] {
            let trust = TrustStore::load(&dir.path().join("app")).unwrap();
            trust.add_trusted(&[7; 32], "laptop").unwrap();
            let (bridge, mut events) = follow(dir.path(), query);
            bridge.revoke([7; 32]);
            assert_eq!(error(&mut events).await, NOT_REVOKED_BY_SERVICE);
            let trust = TrustStore::load(&dir.path().join("app")).unwrap();
            assert!(trust.list_trusted().is_empty());
        }

        let (bridge, mut events) = follow(dir.path(), || Some(ServiceState::NotInstalled));
        bridge.revoke([7; 32]);
        drop(bridge);
        while let Ok(Some(event)) = timeout(Duration::from_millis(500), events.recv()).await {
            assert!(!matches!(event, HostEvent::Error(_)), "{event:?}");
        }
    }

    #[tokio::test]
    async fn blocking_reports_the_list_and_warns_if_a_service_cannot_be_told() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("app");
        let trust = TrustStore::load(&app_dir).unwrap();
        trust.add_trusted(&[7; 32], "laptop").unwrap();
        let (bridge, mut events) = follow(dir.path(), || Some(ServiceState::Stopped));
        let (sender, mut lists) = mpsc::unbounded_channel();
        bridge.subscribe_blocked(sender);

        bridge.block([7; 32], "laptop".into());
        assert_eq!(error(&mut events).await, NOT_BLOCKED_BY_SERVICE);
        let blocked = lists.recv().await.unwrap();
        assert_eq!(blocked[0].name, "laptop");
        let trust = TrustStore::load(&app_dir).unwrap();
        assert!(trust.list_trusted().is_empty());
        assert_eq!(trust.list_blocked(), blocked);

        bridge.unblock(blocked[0].device_id.clone());
        assert_eq!(error(&mut events).await, NOT_UNBLOCKED_BY_SERVICE);
        assert!(lists.recv().await.unwrap().is_empty());
        let trust = TrustStore::load(&app_dir).unwrap();
        assert!(trust.list_blocked().is_empty());
    }

    #[tokio::test]
    async fn revoking_warns_if_the_service_fails_to() {
        let dir = tempfile::tempdir().unwrap();
        let service_dir = dir.path().join("service");
        let (pairing, prompts) = mpsc::channel(1);
        let (_sessions, sessions) = mpsc::unbounded_channel();
        let mut config = HostConfig::new(service_dir.clone(), pairing);
        config.bind_addr = (Ipv4Addr::LOCALHOST, 0).into();
        config.files = FileAccess::Jailed(dir.path().join("files"));
        config.backend = Arc::new(StubBackend);
        let host = HostServer::start(config).await.unwrap();
        host.trust().add_trusted(&[7; 32], "laptop").unwrap();
        // Files cannot replace folders.
        let list = service_dir.join("trusted_clients.json");
        std::fs::remove_file(&list).unwrap();
        std::fs::create_dir(&list).unwrap();
        tokio::spawn(async move {
            iris_host::control_ipc::serve(&host, &service_dir, prompts, sessions, false).await;
        });
        let descriptor = dir.path().join("service/control_ipc.json");
        while !descriptor.exists() {
            sleep(Duration::from_millis(5)).await;
        }

        // Without a service, there are no errors until the app has connected to it.
        let (bridge, mut events) = follow(dir.path(), || Some(ServiceState::NotInstalled));
        let revoking = async {
            loop {
                bridge.revoke([7; 32]);
                sleep(Duration::from_millis(50)).await;
            }
        };
        let error = tokio::select! {
            error = error(&mut events) => error,
            () = revoking => unreachable!(),
        };
        assert!(error.starts_with(NOT_REVOKED_BY_SERVICE), "{error}");
        assert!(error.contains("trusted_clients.json"), "{error}");
    }

    #[tokio::test]
    async fn the_service_shares_while_the_app_is_open_and_wants_it_to() {
        let dir = tempfile::tempdir().unwrap();
        let service_dir = dir.path().join("service");
        let (pairing, prompts) = mpsc::channel(1);
        let (_sessions, sessions) = mpsc::unbounded_channel();
        let mut config = HostConfig::new(service_dir.clone(), pairing);
        config.bind_addr = (Ipv4Addr::LOCALHOST, 0).into();
        config.files = FileAccess::Jailed(dir.path().join("files"));
        config.backend = Arc::new(StubBackend);
        config.require_app_connected = true;
        let host = Arc::new(HostServer::start(config).await.unwrap());
        let served = host.clone();
        tokio::spawn(async move {
            iris_host::control_ipc::serve(&served, &service_dir, prompts, sessions, false).await;
        });
        /// Skips to the next change of whether this device is shared.
        async fn shares(events: &mut UnboundedReceiver<HostEvent>) -> bool {
            let wait = async {
                loop {
                    match events.recv().await.unwrap() {
                        HostEvent::Listening { .. } => return true,
                        HostEvent::Stopped => return false,
                        HostEvent::Failed(error) => panic!("{error}"),
                        _ => {}
                    }
                }
            };
            timeout(Duration::from_secs(10), wait).await.unwrap()
        }

        assert!(!host.is_sharing_enabled());
        assert!(!host.is_camera_monitor_allowed());
        let (bridge, mut events) = follow(dir.path(), || Some(ServiceState::Running));
        // Most likely before the service is connected, which is told then.
        bridge.allow_camera_monitor(true);
        assert!(shares(&mut events).await);
        assert!(host.is_sharing_enabled());
        while !host.is_camera_monitor_allowed() {
            sleep(Duration::from_millis(20)).await;
        }
        bridge.stop();
        assert!(!shares(&mut events).await);
        assert!(!host.is_sharing_enabled());
        bridge.start(7890);
        assert!(shares(&mut events).await);
        assert!(host.is_sharing_enabled());

        // The app is gone without a word.
        drop((bridge, events));
        let paused = async {
            while host.is_sharing_enabled() {
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(Duration::from_secs(10), paused).await.unwrap();
    }

    #[tokio::test]
    async fn renaming_a_client_reports_and_keeps_the_new_name() {
        let dir = tempfile::tempdir().unwrap();
        let key = [7; 32];
        let trust = TrustStore::load(dir.path()).unwrap();
        trust.add_trusted(&key, "laptop").unwrap();
        let settings = HostSettings {
            data_dir: dir.path().into(),
            service_dir: None,
            files: FileAccess::Jailed(dir.path().into()),
            ip: Ipv4Addr::LOCALHOST.into(),
        };
        let bridge = HostBridge::new(&Handle::current(), settings);
        let (sender, mut events) = mpsc::unbounded_channel();
        bridge.subscribe(sender);
        bridge.rename(key, "work laptop".into());

        let mut names = Vec::new();
        while names.len() < 2 {
            let event = tokio::time::timeout(Duration::from_secs(10), events.recv());
            if let HostEvent::TrustedClients(trusted) = event.await.unwrap().unwrap() {
                names.extend(trusted.into_iter().map(|peer| peer.name));
            }
        }
        assert_eq!(names, ["laptop", "work laptop"]);
        let trust = TrustStore::load(dir.path()).unwrap();
        assert_eq!(trust.list_trusted()[0].label, "work laptop");
    }
}
