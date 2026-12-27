//! Lets the app decide for a host that has no window of its own, the service for remote unlock:
//! who may connect, and what connected devices may do.
//!
//! The host listens on a loopback port and writes that and a secret to a file that only the user in
//! front of this computer can read. Both sides then send one JSON message per line.

use std::{
    collections::HashMap,
    io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use iris_proto::auth::content_sha256;
use iris_voxl::protected_windows::{register_protected_window, unregister_protected_window};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{interval, sleep, sleep_until, timeout, Instant},
};
use tokio_util::codec::{Framed, LinesCodec};

use crate::{storage, ActiveSessionInfo, HostHandle, HostSessionEvent, PairingPrompt};
use crate::{HostError, SessionPermissions};

const FILE: &str = "control_ipc.json";
const MAX_MESSAGE: usize = 1 << 20;
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
/// How often withdrawn pairing requests are looked for.
const CHECK: Duration = Duration::from_millis(500);
/// How long sharing goes on without an app, which may only have lost its connection.
const APP_GRACE: Duration = Duration::from_millis(1500);

type Lines = Framed<TcpStream, LinesCodec>;

#[derive(Serialize, Deserialize)]
struct Descriptor {
    port: u16,
    token: String,
}

/// An unknown device that waits for an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPairing {
    pub request_id: u64,
    /// Chosen by the device; proves nothing.
    pub device_name: String,
    /// Also tells the device ID.
    pub public_key: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceMessage {
    /// Always the first message.
    Snapshot {
        sessions: Vec<ActiveSessionInfo>,
        pending_pairings: Vec<PendingPairing>,
        /// `None` from hosts that share whether or not an app is open, as older services do. They
        /// don't take [`AppMessage::SetSharing`].
        #[serde(default)]
        sharing_enabled: Option<bool>,
        /// Whether clients may use the cameras and the microphone. `None` from older services, which
        /// don't take [`AppMessage::AllowCameraMonitor`].
        #[serde(default)]
        camera_monitor: Option<bool>,
    },
    /// Answers [`AppMessage::SetSharing`], also if nothing changed.
    SharingChanged {
        enabled: bool,
    },
    SessionConnected(ActiveSessionInfo),
    SessionDisconnected {
        session_id: u64,
    },
    PairingRequested(PendingPairing),
    /// The device gave up, or another app has answered.
    PairingCancelled {
        request_id: u64,
    },
    /// Answers [`AppMessage::RevokeClient`]. With an error, the device is still trusted.
    ClientRevoked {
        device_id: String,
        error: Option<String>,
    },
    /// Answers [`AppMessage::BlockClient`]. With an error, the device may still be trusted.
    ClientBlocked {
        device_id: String,
        error: Option<String>,
    },
    /// Answers [`AppMessage::UnblockClient`]. With an error, the device is still blocked.
    ClientUnblocked {
        device_id: String,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppMessage {
    /// Always the first message.
    Auth {
        token: String,
    },
    /// See [`HostConfig::require_app_connected`](crate::HostConfig::require_app_connected).
    SetSharing {
        enabled: bool,
    },
    /// See [`HostHandle::allow_camera_monitor`].
    AllowCameraMonitor {
        allowed: bool,
    },
    SetSessionPermissions {
        session_id: u64,
        permissions: SessionPermissions,
    },
    DisconnectSession {
        session_id: u64,
    },
    RespondPairing {
        request_id: u64,
        accepted: bool,
    },
    /// Also ends the device's sessions.
    RevokeClient {
        device_id: String,
    },
    /// Also revokes it.
    BlockClient {
        device_id: String,
        name: String,
    },
    UnblockClient {
        device_id: String,
    },
    RenameClient {
        device_id: String,
        name: String,
    },
    /// Takes a [`window_id`](iris_voxl::protected_windows::window_id). Holds until the connection
    /// ends.
    RegisterProtectedWindow {
        handle: usize,
    },
    UnregisterProtectedWindow {
        handle: usize,
    },
}

fn lines(stream: TcpStream) -> Lines {
    let _ = stream.set_nodelay(true);
    Framed::new(stream, LinesCodec::new_with_max_length(MAX_MESSAGE))
}

async fn send(lines: &mut Lines, message: &impl Serialize) -> io::Result<()> {
    let line = serde_json::to_string(message)?;
    lines.send(line).await.map_err(io::Error::other)
}

/// `None` once the connection is of no more use. Loses nothing when dropped early.
async fn receive<T: DeserializeOwned>(lines: &mut Lines) -> Option<T> {
    let line = lines.next().await?.ok()?;
    serde_json::from_str(&line)
        .map_err(|e| log::warn!("control connection: {e}"))
        .ok()
}

/// The app's end.
pub struct ControlIpcClient(Lines);

impl ControlIpcClient {
    /// Connects to the host with this data directory.
    pub async fn connect(data_dir: &Path) -> io::Result<Self> {
        let descriptor = tokio::fs::read(data_dir.join(FILE)).await?;
        let Descriptor { port, token } = serde_json::from_slice(&descriptor)?;
        let mut lines = lines(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?);
        send(&mut lines, &AppMessage::Auth { token }).await?;
        Ok(Self(lines))
    }

    pub async fn send(&mut self, message: &AppMessage) -> io::Result<()> {
        send(&mut self.0, message).await
    }

    /// `None` once the host has gone. Loses nothing when dropped early.
    pub async fn receive(&mut self) -> Option<ServiceMessage> {
        receive(&mut self.0).await
    }
}

/// Where apps connect. Dropping it removes the file.
struct Listener {
    tcp: TcpListener,
    token_hash: [u8; 32],
    path: PathBuf,
    descriptor: Vec<u8>,
}

impl Listener {
    async fn open(data_dir: &Path) -> Result<Self, HostError> {
        let path = data_dir.join(FILE);
        let secret: [u8; 32] = rand::random();
        let token: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        let token_hash = content_sha256(token.as_bytes());
        let bound = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
        let bound = bound.and_then(|tcp| Ok((tcp.local_addr()?.port(), tcp)));
        let (port, tcp) = bound.map_err(storage::error(&path))?;
        let descriptor = serde_json::to_vec(&Descriptor { port, token })
            .map_err(|e| storage::error(&path)(e.into()))?;
        storage::replace(&path, &descriptor)?;
        Ok(Self {
            tcp,
            token_hash,
            path,
            descriptor,
        })
    }

    async fn accept(&self) -> TcpStream {
        loop {
            match self.tcp.accept().await {
                Ok((stream, _)) => return stream,
                Err(e) => {
                    log::warn!("accepting a control connection: {e}");
                    sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // On macOS, the host of the next session may have replaced it already.
        if std::fs::read(&self.path).is_ok_and(|found| found == self.descriptor) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Answers the pairing requests of `host`, and lets apps that find the file in `data_dir` do so and
/// control its sessions. Both channels must be the ones it was started with. Runs until dropped.
pub async fn serve(
    host: &HostHandle,
    data_dir: &Path,
    mut prompts: mpsc::Receiver<PairingPrompt>,
    mut sessions: mpsc::UnboundedReceiver<HostSessionEvent>,
    auto_approve: bool,
) {
    let listener = Listener::open(data_dir)
        .await
        .map_err(|e| log::warn!("the app cannot control this host: {e}"))
        .ok();
    // The service's folder is closed to the user, who may also not have signed in yet.
    #[cfg(windows)]
    let mut locked = listener
        .as_ref()
        .filter(|_| iris_voxl::win_desktop::is_running_as_system());
    let (sender, mut heard) = mpsc::unbounded_channel();
    let mut connections = JoinSet::new();
    let mut next_app = 0;
    let mut desk = Desk {
        host,
        auto_approve,
        apps: HashMap::new(),
        sessions: Vec::new(),
        waiting: Vec::new(),
        next_request: 0,
        pause_at: None,
    };
    let mut check = interval(CHECK);
    loop {
        tokio::select! {
            Some(stream) = async { Some(listener.as_ref()?.accept().await) } => {
                let token_hash = listener.as_ref().map(|l| l.token_hash).unwrap_or_default();
                connections.spawn(connection(stream, next_app, token_hash, sender.clone()));
                next_app += 1;
            }
            Some(_) = connections.join_next() => {}
            Some(prompt) = prompts.recv() => desk.ask(prompt),
            Some(event) = sessions.recv() => desk.session(event),
            Some((app, heard)) = heard.recv() => desk.hear(app, heard),
            Some(()) = async { sleep_until(desk.pause_at?).await; Some(()) } => {
                log::info!("sharing is paused until Iris is open");
                desk.set_sharing(false);
            }
            _ = check.tick() => {
                desk.withdraw();
                #[cfg(windows)]
                if let Some(listener) = locked {
                    match access::allow_signed_in_user(&listener.path) {
                        Ok(false) => {}
                        Ok(true) => locked = None,
                        Err(e) => {
                            log::warn!("the app cannot control this host: {e}");
                            locked = None;
                        }
                    }
                }
            }
        }
    }
}

enum Heard {
    Joined(mpsc::UnboundedSender<ServiceMessage>),
    Said(AppMessage),
    Left,
}

/// The windows that one app has registered.
#[derive(Default)]
struct Protected(Vec<usize>);

impl Protected {
    fn add(&mut self, id: usize) {
        if !self.0.contains(&id) {
            register_protected_window(id);
            self.0.push(id);
        }
    }

    fn remove(&mut self, id: usize) {
        if let Some(index) = self.0.iter().position(|known| *known == id) {
            unregister_protected_window(self.0.swap_remove(index));
        }
    }
}

/// The system may give the windows of an app that crashed to another one.
impl Drop for Protected {
    fn drop(&mut self) {
        for id in &self.0 {
            unregister_protected_window(*id);
        }
    }
}

async fn connection(
    stream: TcpStream,
    app: u64,
    token_hash: [u8; 32],
    desk: mpsc::UnboundedSender<(u64, Heard)>,
) {
    let mut lines = lines(stream);
    let Ok(Some(AppMessage::Auth { token })) = timeout(AUTH_TIMEOUT, receive(&mut lines)).await
    else {
        return;
    };
    // Hashed, so that comparing takes the same time however much of a guess is right.
    if content_sha256(token.as_bytes()) != token_hash {
        return log::warn!("refused a control connection with a wrong token");
    }
    let (sender, mut outgoing) = mpsc::unbounded_channel();
    let mut protected = Protected::default();
    let _ = desk.send((app, Heard::Joined(sender)));
    loop {
        tokio::select! {
            message = receive(&mut lines) => match message {
                Some(AppMessage::RegisterProtectedWindow { handle }) => protected.add(handle),
                Some(AppMessage::UnregisterProtectedWindow { handle }) => protected.remove(handle),
                Some(message) => {
                    let _ = desk.send((app, Heard::Said(message)));
                }
                None => break,
            },
            Some(message) = outgoing.recv() => {
                if send(&mut lines, &message).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = desk.send((app, Heard::Left));
}

/// What apps are told about, and what they decide.
struct Desk<'a> {
    host: &'a HostHandle,
    auto_approve: bool,
    apps: HashMap<u64, mpsc::UnboundedSender<ServiceMessage>>,
    sessions: Vec<ActiveSessionInfo>,
    /// Dropping an answer's sender declines because nobody is there.
    waiting: Vec<(PendingPairing, oneshot::Sender<bool>)>,
    next_request: u64,
    /// When sharing ends, unless an app connects before.
    pause_at: Option<Instant>,
}

impl Desk<'_> {
    fn tell(&self, message: ServiceMessage) {
        for app in self.apps.values() {
            let _ = app.send(message.clone());
        }
    }

    fn set_sharing(&mut self, enabled: bool) {
        self.pause_at = None;
        self.host.set_sharing_enabled(enabled);
        self.tell(ServiceMessage::SharingChanged { enabled });
    }

    fn ask(&mut self, prompt: PairingPrompt) {
        // Paused since the device asked. It has been told.
        if !self.host.is_sharing_enabled() {
            return;
        }
        let (name, id) = (&prompt.device_name, &prompt.device_id);
        if self.auto_approve {
            log::warn!("pairing with {name} ({id}) without asking");
            let _ = prompt.responder.send(true);
        } else if self.apps.is_empty() {
            log::warn!("refused to pair with {name} ({id}): Iris is not open to ask in");
            // The client is told so when the prompt is dropped.
        } else {
            let request = PendingPairing {
                request_id: self.next_request,
                device_name: prompt.device_name,
                public_key: prompt.public_key,
            };
            self.next_request += 1;
            self.tell(ServiceMessage::PairingRequested(request.clone()));
            self.waiting.push((request, prompt.responder));
        }
    }

    fn session(&mut self, event: HostSessionEvent) {
        let message = match event {
            HostSessionEvent::Connected(session) => {
                self.sessions.push(session.clone());
                ServiceMessage::SessionConnected(session)
            }
            HostSessionEvent::Disconnected(session_id) => {
                self.sessions.retain(|s| s.session_id != session_id);
                ServiceMessage::SessionDisconnected { session_id }
            }
        };
        self.tell(message);
    }

    fn hear(&mut self, app: u64, heard: Heard) {
        match heard {
            Heard::Joined(sender) => {
                let _ = sender.send(ServiceMessage::Snapshot {
                    sessions: self.sessions.clone(),
                    pending_pairings: self.waiting.iter().map(|(p, _)| p.clone()).collect(),
                    sharing_enabled: self
                        .host
                        .requires_app()
                        .then(|| self.host.is_sharing_enabled()),
                    camera_monitor: Some(self.host.is_camera_monitor_allowed()),
                });
                self.pause_at = None;
                self.apps.insert(app, sender);
            }
            Heard::Left => {
                self.apps.remove(&app);
                if self.apps.is_empty() {
                    self.waiting.clear();
                    if self.host.requires_app() && self.host.is_sharing_enabled() {
                        self.pause_at = Some(Instant::now() + APP_GRACE);
                    }
                }
            }
            Heard::Said(message) => self.obey(message),
        }
    }

    fn obey(&mut self, message: AppMessage) {
        match message {
            AppMessage::SetSharing { enabled } => {
                // Another host would stay paused after the app has gone.
                if self.host.requires_app() {
                    self.set_sharing(enabled);
                }
            }
            AppMessage::AllowCameraMonitor { allowed } => self.host.allow_camera_monitor(allowed),
            AppMessage::SetSessionPermissions {
                session_id,
                permissions,
            } => {
                self.host.set_session_permissions(session_id, permissions);
                let mut sessions = self.sessions.iter_mut();
                if let Some(session) = sessions.find(|s| s.session_id == session_id) {
                    session.permissions = permissions;
                }
            }
            AppMessage::DisconnectSession { session_id } => {
                self.host.disconnect_session(session_id);
            }
            AppMessage::RespondPairing {
                request_id,
                accepted,
            } => {
                let mut waiting = self.waiting.iter();
                if let Some(index) = waiting.position(|(p, _)| p.request_id == request_id) {
                    let (_, responder) = self.waiting.swap_remove(index);
                    let _ = responder.send(accepted);
                    self.tell(ServiceMessage::PairingCancelled { request_id });
                }
            }
            AppMessage::RevokeClient { device_id } => {
                let error = self.host.revoke(&device_id).err().map(|e| e.to_string());
                if let Some(error) = &error {
                    log::error!("cannot revoke {device_id}: {error}");
                }
                self.tell(ServiceMessage::ClientRevoked { device_id, error });
            }
            AppMessage::BlockClient { device_id, name } => {
                let blocked = self.host.block_client(&device_id, Some(name));
                let error = blocked.err().map(|e| e.to_string());
                if let Some(error) = &error {
                    log::error!("cannot block {device_id}: {error}");
                }
                self.tell(ServiceMessage::ClientBlocked { device_id, error });
            }
            AppMessage::UnblockClient { device_id } => {
                let unblocked = self.host.unblock_client(&device_id);
                let error = unblocked.err().map(|e| e.to_string());
                if let Some(error) = &error {
                    log::error!("cannot unblock {device_id}: {error}");
                }
                self.tell(ServiceMessage::ClientUnblocked { device_id, error });
            }
            AppMessage::RenameClient { device_id, name } => {
                let trust = self.host.trust();
                let key = trust.get_public_key(&device_id);
                if let Some(Err(e)) = key.map(|key| trust.rename_trusted(&key, &name)) {
                    log::error!("cannot rename {device_id}: {e}");
                }
            }
            // The connection has handled the others.
            AppMessage::Auth { .. }
            | AppMessage::RegisterProtectedWindow { .. }
            | AppMessage::UnregisterProtectedWindow { .. } => {}
        }
    }

    /// Forgets the requests of devices that have left.
    fn withdraw(&mut self) {
        let gone = self
            .waiting
            .extract_if(.., |(_, responder)| responder.is_closed());
        for (PendingPairing { request_id, .. }, _) in gone.collect::<Vec<_>>() {
            self.tell(ServiceMessage::PairingCancelled { request_id });
        }
    }
}

#[cfg(windows)]
mod access {
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        path::Path,
    };

    use windows::{
        core::{Result, HSTRING, PWSTR},
        Win32::{
            Foundation::{LocalFree, HANDLE, HLOCAL},
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                    SDDL_REVISION_1,
                },
                GetTokenInformation, SetFileSecurityW, TokenUser, DACL_SECURITY_INFORMATION,
                PSECURITY_DESCRIPTOR, TOKEN_USER,
            },
            System::{
                RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken},
                Threading::GetCurrentProcessId,
            },
        },
    };

    /// Lets the user of this process's session read `path`. `false` while nobody is signed in to it.
    /// Another user gets another session, and so another host. Needs `LocalSystem`.
    pub fn allow_signed_in_user(path: &Path) -> Result<bool> {
        let mut session = 0;
        let mut token = HANDLE::default();
        // SAFETY: the results outlive the calls, and the token is new and ours.
        let token = unsafe {
            ProcessIdToSessionId(GetCurrentProcessId(), &mut session)?;
            if WTSQueryUserToken(session, &mut token).is_err() {
                return Ok(false);
            }
            OwnedHandle::from_raw_handle(token.0)
        };
        allow(path, &token).map(|()| true)
    }

    /// Lets the owner of `token` read `path`, besides `LocalSystem` and administrators. That is
    /// enough also in a folder that is closed to them.
    pub fn allow(path: &Path, token: &OwnedHandle) -> Result<()> {
        // Room for the struct and the longest SID (68 bytes), aligned for its pointer.
        let mut user = [0u64; 16];
        let mut sid = PWSTR::null();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: Windows fills `user` with a `TOKEN_USER`, and allocates the string and the
        // descriptor, which are freed after their last use.
        unsafe {
            GetTokenInformation(
                HANDLE(token.as_raw_handle()),
                TokenUser,
                Some(user.as_mut_ptr().cast()),
                size_of_val(&user) as u32,
                &mut 0,
            )?;
            let user = &*user.as_ptr().cast::<TOKEN_USER>();
            ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
            let rules = format!(
                "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;{})",
                String::from_utf16_lossy(sid.as_wide())
            );
            LocalFree(Some(HLOCAL(sid.0.cast())));
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(rules),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
            let path = HSTRING::from(path.as_os_str());
            let set = SetFileSecurityW(&path, DACL_SECURITY_INFORMATION, descriptor);
            LocalFree(Some(HLOCAL(descriptor.0)));
            set.ok()
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};

    use windows::Win32::{
        Foundation::HANDLE,
        Security::TOKEN_QUERY,
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    use super::*;

    #[test]
    fn the_user_can_only_read_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(&path, "{}").unwrap();
        let mut token = HANDLE::default();
        let token = unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).unwrap();
            OwnedHandle::from_raw_handle(token.0)
        };
        access::allow(&path, &token).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        let rules = crate::self_install::security(&path).unwrap();
        let (_, rules) = rules.split_once("D:P").unwrap();
        assert_eq!(rules.matches("(A;").count(), 3, "{rules}");
        assert!(rules.contains("(A;;FR;;;"), "{rules}");
    }
}
