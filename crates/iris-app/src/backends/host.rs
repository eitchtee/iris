//! Shares this device through `iris-host`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use iris_host::trust::TrustStore;
use iris_host::{
    self_install, FileAccess, HostConfig, HostError, HostHandle, HostServer, HostSessionEvent,
    PairingPrompt, SessionPermissions,
};
use iris_proto::auth::DeviceId;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, Notify};
use tokio::time::interval;

use crate::integration::HostBackendBridge;
use crate::state::{HostEvent, PeerInfo};

/// How often viewers, pairings and withdrawn requests are checked.
const TICK: Duration = Duration::from_millis(500);

pub struct HostSettings {
    /// The app's own directory, so that the host has the identity the UI shows.
    pub data_dir: PathBuf,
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
    Rename([u8; 32], String),
    SetPermissions(u64, SessionPermissions),
    Disconnect(u64),
    SetRemoteUnlock(bool),
}

/// Hands every call to a task that owns the host.
pub struct HostBridge {
    commands: UnboundedSender<Command>,
    files: FileAccess,
}

impl HostBridge {
    pub fn new(runtime: &Handle, settings: HostSettings) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let files = settings.files.clone();
        runtime.spawn(run(settings, receiver));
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

    fn rename(&self, public_key: [u8; 32], label: String) {
        self.send(Command::Rename(public_key, label));
    }

    fn set_session_permissions(&self, session_id: u64, permissions: SessionPermissions) {
        self.send(Command::SetPermissions(session_id, permissions));
    }

    fn disconnect_session(&self, session_id: u64) {
        self.send(Command::Disconnect(session_id));
    }

    fn set_remote_unlock(&self, enabled: bool) {
        self.send(Command::SetRemoteUnlock(enabled));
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
    fn query() -> Option<ServiceState> {
        self_install::status().ok()
    }

    #[cfg(windows)]
    fn query() -> Option<ServiceState> {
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
    viewers: usize,
    /// As last reported.
    trusted: Option<Vec<PeerInfo>>,
}

async fn run(settings: HostSettings, mut commands: UnboundedReceiver<Command>) {
    let (pairing, mut prompts) = mpsc::channel(8);
    let (sessions, mut session_events) = mpsc::unbounded_channel();
    let mut sharing = Sharing {
        settings,
        pairing,
        sessions,
        events: None,
        service_changed: Arc::default(),
        host: None,
        waiting: HashMap::new(),
        viewers: 0,
        trusted: None,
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
                self.trusted = None;
                self.report_trusted();
            }
            Command::Start(port) => {
                self.stop().await;
                self.start(port).await;
            }
            Command::Stop => {
                self.stop().await;
                self.emit(HostEvent::Stopped);
            }
            Command::Decide(key, accepted) => {
                if let Some(responder) = self.waiting.remove(&key) {
                    let _ = responder.send(accepted);
                }
            }
            Command::Revoke(key) => {
                let id = DeviceId::from_public_key(&key).to_string();
                // A running host ends the sessions of a client that is no longer trusted.
                if let Err(error) = self.with_trust(|trust| trust.remove_trusted(&id)) {
                    self.emit(HostEvent::Error(format!(
                        "Could not revoke this device: {error}"
                    )));
                }
                self.report_trusted();
            }
            Command::Rename(key, label) => {
                if let Err(error) = self.with_trust(|trust| trust.rename_trusted(&key, &label)) {
                    self.emit(HostEvent::Error(format!(
                        "Could not rename this device: {error}"
                    )));
                }
                self.report_trusted();
            }
            Command::SetPermissions(id, permissions) => {
                if let Some(host) = &self.host {
                    host.set_session_permissions(id, permissions);
                }
            }
            Command::Disconnect(id) => {
                if let Some(host) = &self.host {
                    host.disconnect_session(id);
                }
            }
            Command::SetRemoteUnlock(enabled) => {
                if enabled {
                    self.stop().await;
                    self.emit(HostEvent::Stopped);
                }
                self.change_remote_unlock(enabled);
            }
        }
    }

    async fn start(&mut self, port: u16) {
        let settings = &self.settings;
        let mut config = HostConfig::new(settings.data_dir.clone(), self.pairing.clone());
        config.files = settings.files.clone();
        config.sessions = Some(self.sessions.clone());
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
        self.waiting.clear();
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
        let trusted = match self.with_trust(|trust| Ok(trust.list_trusted())) {
            Ok(trusted) => trusted,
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
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    #[tokio::test]
    async fn renaming_a_client_reports_and_keeps_the_new_name() {
        let dir = tempfile::tempdir().unwrap();
        let key = [7; 32];
        let trust = TrustStore::load(dir.path()).unwrap();
        trust.add_trusted(&key, "laptop").unwrap();
        let settings = HostSettings {
            data_dir: dir.path().into(),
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
