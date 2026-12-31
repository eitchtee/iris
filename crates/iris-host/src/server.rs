//! The HTTPS server that sessions and file transfers run on.

use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    extract::{ws::WebSocketUpgrade, State},
    response::Response,
    routing::get,
    Json, Router,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto,
    service::TowerToHyperService,
};
use iris_proto::{
    auth::{content_sha256, DeviceId, DeviceIdentity},
    protocol::PROTOCOL_VERSION,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_rustls::TlsAcceptor;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    clean_name,
    discovery::HostAdvertiser,
    files, quic, session, storage, tls,
    trust::{load_or_create_identity, BlockedClient, PairingPrompt, TrustStore},
    FileAccess, HostBackend, HostError, LiveHostBackend,
};

/// Room for a 15 MiB clipboard image in base64.
const MAX_MESSAGE: usize = 32 << 20;

/// How long a client gets for the TLS handshake, and then for its HTTP request headers.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client that this host's user disconnected is refused. Clients take the end of a
/// connection for a lost link and come back within seconds, but give up once they are refused.
const REFUSE_AFTER_DISCONNECT: Duration = Duration::from_secs(10);

pub struct HostConfig {
    /// Holds the host's identity, certificate and pairings.
    pub data_dir: PathBuf,
    /// An unspecified address of either family stands for every address of both.
    pub bind_addr: SocketAddr,
    pub device_name: String,
    /// More names for the certificate, if it doesn't exist yet.
    pub extra_hosts: Vec<String>,
    pub files: FileAccess,
    /// Announce the host on the LAN. Never done when bound to a loopback address.
    pub advertise: bool,
    /// Where unknown clients that ask to pair are sent.
    pub pairing: mpsc::Sender<PairingPrompt>,
    /// Hears of every session that starts or ends.
    pub sessions: Option<mpsc::UnboundedSender<HostSessionEvent>>,
    /// For the service: refuse everyone until an app that is connected through
    /// [`control_ipc`](crate::control_ipc) turns sharing on, and again once no app is.
    pub require_app_connected: bool,
    /// Whether paired clients may watch the cameras and listen to the microphone. See
    /// [`HostHandle::allow_camera_monitor`].
    pub allow_camera_monitor: bool,
    pub backend: Arc<dyn HostBackend>,
}

impl HostConfig {
    pub fn new(data_dir: PathBuf, pairing: mpsc::Sender<PairingPrompt>) -> Self {
        Self {
            files: FileAccess::FullSystem,
            data_dir,
            bind_addr: (Ipv4Addr::UNSPECIFIED, 7890).into(),
            device_name: gethostname::gethostname().to_string_lossy().into_owned(),
            extra_hosts: Vec::new(),
            advertise: true,
            pairing,
            sessions: None,
            require_app_connected: false,
            allow_camera_monitor: false,
            backend: Arc::new(LiveHostBackend::new()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostStatus {
    pub running: bool,
    /// With the real port, if the configured one was 0.
    pub bind_addr: SocketAddr,
    pub device_id: String,
    pub connected_clients: usize,
    /// The display streamed to the client that connected last.
    pub active_display_id: Option<String>,
}

/// What a session may do, besides showing the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPermissions {
    /// Keyboard, mouse, gamepads and Ctrl+Alt+Del.
    pub input: bool,
    /// Both ways.
    pub clipboard: bool,
    pub audio: bool,
    pub files: bool,
}

impl Default for SessionPermissions {
    fn default() -> Self {
        Self {
            input: true,
            clipboard: true,
            audio: true,
            files: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveSessionInfo {
    /// Never used again while this program runs.
    pub session_id: u64,
    pub device_id: String,
    /// The label it was given when it was paired or renamed.
    pub device_name: String,
    pub permissions: SessionPermissions,
    /// It gets the cameras and the microphone instead of the screen.
    #[serde(default)]
    pub camera_monitor: bool,
    /// It only sends input, and gets nothing of the screen.
    #[serde(default)]
    pub remote_control: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostSessionEvent {
    Connected(ActiveSessionInfo),
    /// The session with this ID has ended, for whatever reason.
    Disconnected(u64),
}

/// An authenticated session. It ends when this is removed.
pub(crate) struct Live {
    pub session_id: u64,
    pub public_key: [u8; 32],
    pub permissions: watch::Sender<SessionPermissions>,
    /// Hashed, so that comparing it takes the same time however much of a guess is right.
    pub token_hash: [u8; 32],
    /// Takes QUIC connections that have shown the token.
    pub media: mpsc::Sender<quinn::Connection>,
    pub display_id: Option<String>,
}

impl Live {
    /// Also stops what is under way before the session's own task gets to run.
    fn end(self) {
        self.permissions.send_replace(SessionPermissions {
            input: false,
            clipboard: false,
            audio: false,
            files: false,
        });
    }
}

/// What connections share.
pub(crate) struct Host {
    pub identity: DeviceIdentity,
    pub device_name: String,
    pub bind_addr: SocketAddr,
    pub trust: Arc<TrustStore>,
    /// A folder in it is resolved, so that resolved client paths can be compared with it.
    pub files: FileAccess,
    pub backend: Arc<dyn HostBackend>,
    pub pairing: mpsc::Sender<PairingPrompt>,
    pub sessions: Option<mpsc::UnboundedSender<HostSessionEvent>>,
    pub live: Mutex<Vec<Live>>,
    /// Changes when someone at this computer ends the privacy screens of all sessions.
    pub privacy_exit: watch::Sender<()>,
    /// While `false`, everyone is refused.
    sharing: watch::Sender<bool>,
    /// Whether clients may use the cameras and the microphone.
    pub camera_monitor: watch::Sender<bool>,
    require_app_connected: bool,
    /// Whether clients can attach QUIC connections.
    pub quic: bool,
    /// Clients that the user disconnected, and when.
    refused: Mutex<HashMap<[u8; 32], Instant>>,
    pub started: Instant,
    pub cancel: CancellationToken,
    tasks: TaskTracker,
}

impl Host {
    /// What the session with this token may do, now and later. `None` if there is no such session.
    pub fn permissions(&self, token: &str) -> Option<watch::Receiver<SessionPermissions>> {
        let hash = content_sha256(token.as_bytes());
        let live = self.live.lock();
        let session = live.iter().find(|l| l.token_hash == hash)?;
        Some(session.permissions.subscribe())
    }

    /// Where the session with this token takes its QUIC connection.
    pub fn media(&self, token: &[u8]) -> Option<mpsc::Sender<quinn::Connection>> {
        let hash = content_sha256(token);
        let live = self.live.lock();
        let session = live.iter().find(|l| l.token_hash == hash)?;
        Some(session.media.clone())
    }

    /// The user has just disconnected this client.
    pub fn refuses(&self, public_key: &[u8; 32]) -> bool {
        let refused = self.refused.lock();
        refused
            .get(public_key)
            .is_some_and(|since| since.elapsed() < REFUSE_AFTER_DISCONNECT)
    }

    pub fn is_sharing(&self) -> bool {
        *self.sharing.borrow()
    }

    /// Returns once sharing is paused.
    pub async fn paused(&self) {
        // Cannot fail, as the sender is in `self`.
        let _ = self.sharing.subscribe().wait_for(|sharing| !sharing).await;
    }

    pub fn tell(&self, event: HostSessionEvent) {
        if let Some(sessions) = &self.sessions {
            let _ = sessions.send(event);
        }
    }
}

pub struct HostServer;

impl HostServer {
    /// Starts serving in the background, until the handle is shut down or dropped.
    pub async fn start(config: HostConfig) -> Result<HostHandle, HostError> {
        let identity = load_or_create_identity(&config.data_dir)?;
        let trust = Arc::new(TrustStore::load(&config.data_dir)?);
        let tls = tls::load_or_create(&config.data_dir, &config.extra_hosts)?;
        let files = match config.files {
            FileAccess::FullSystem => FileAccess::FullSystem,
            FileAccess::Jailed(root) => {
                let resolved = std::fs::create_dir_all(&root).and_then(|()| root.canonicalize());
                FileAccess::Jailed(resolved.map_err(storage::error(&root))?)
            }
        };

        let bind_error = |source: io::Error| HostError::Bind {
            addr: config.bind_addr,
            source,
        };
        let listener = listen(config.bind_addr).await.map_err(bind_error)?;
        let bind_addr = listener.local_addr().map_err(bind_error)?;

        // Sessions work without it.
        let endpoint = quic::bind(bind_addr, tls.quic_config)
            .inspect_err(|e| log::warn!("no QUIC on UDP {bind_addr}, only TCP: {e}"))
            .ok();

        let device_name = clean_name(&config.device_name);
        let mut advertiser = None;
        if config.advertise && !bind_addr.ip().is_loopback() {
            let id = identity.device_id().to_string();
            match HostAdvertiser::start(&id, &device_name, bind_addr.port()) {
                Ok(a) => advertiser = Some(a),
                // Clients can still connect by address.
                Err(e) => log::warn!("not visible on the LAN: {e}"),
            }
        }

        let host = Arc::new(Host {
            identity,
            device_name,
            bind_addr,
            trust,
            files,
            backend: config.backend,
            pairing: config.pairing,
            sessions: config.sessions,
            live: Mutex::default(),
            privacy_exit: watch::Sender::default(),
            sharing: watch::Sender::new(!config.require_app_connected),
            camera_monitor: watch::Sender::new(config.allow_camera_monitor),
            require_app_connected: config.require_app_connected,
            quic: endpoint.is_some(),
            refused: Mutex::default(),
            started: Instant::now(),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });
        let app = Router::new()
            .route("/healthz", get(healthz))
            .route("/ws", get(websocket))
            .merge(files::routes(host.clone()))
            .with_state(host.clone());
        host.tasks
            .spawn(accept(host.clone(), listener, tls.config.into(), app));
        if let Some(endpoint) = endpoint {
            host.tasks.spawn(quic::accept(host.clone(), endpoint));
        }
        Ok(HostHandle {
            host,
            tls_fingerprint: tls.fingerprint,
            advertiser,
        })
    }
}

/// A running host. Dropping it stops the host without waiting.
pub struct HostHandle {
    host: Arc<Host>,
    tls_fingerprint: String,
    advertiser: Option<HostAdvertiser>,
}

impl HostHandle {
    pub fn status(&self) -> HostStatus {
        let live = self.host.live.lock();
        HostStatus {
            running: !self.host.cancel.is_cancelled(),
            bind_addr: self.host.bind_addr,
            device_id: self.host.identity.device_id().to_string(),
            connected_clients: live.len(),
            active_display_id: live.last().and_then(|l| l.display_id.clone()),
        }
    }

    /// See [`tls::certificate_fingerprint`].
    pub fn tls_fingerprint(&self) -> &str {
        &self.tls_fingerprint
    }

    pub fn trust(&self) -> &Arc<TrustStore> {
        &self.host.trust
    }

    /// Takes effect at once, also for file transfers that are running. Does nothing if the session
    /// has ended.
    pub fn set_session_permissions(&self, session_id: u64, permissions: SessionPermissions) {
        let live = self.host.live.lock();
        if let Some(session) = live.iter().find(|l| l.session_id == session_id) {
            session.permissions.send_replace(permissions);
        }
    }

    /// Without sharing, the host refuses everyone and asks nobody about pairing. Turning it off ends
    /// every session and declines pending pairings at once.
    pub fn set_sharing_enabled(&self, enabled: bool) {
        // First, because sessions that start look at it after they are listed as live.
        self.host.sharing.send_replace(enabled);
        if !enabled {
            self.host.live.lock().drain(..).for_each(Live::end);
        }
    }

    pub fn is_sharing_enabled(&self) -> bool {
        self.host.is_sharing()
    }

    /// Turning it off ends every session that uses the cameras or the microphone at once.
    pub fn allow_camera_monitor(&self, allowed: bool) {
        self.host.camera_monitor.send_replace(allowed);
    }

    pub fn is_camera_monitor_allowed(&self) -> bool {
        *self.host.camera_monitor.borrow()
    }

    /// See [`HostConfig::require_app_connected`].
    pub(crate) fn requires_app(&self) -> bool {
        self.host.require_app_connected
    }

    /// Ends one session, its file transfers too, and refuses its client for a moment so that it
    /// doesn't reconnect by itself.
    pub fn disconnect_session(&self, session_id: u64) {
        let mut live = self.host.live.lock();
        let Some(index) = live.iter().position(|l| l.session_id == session_id) else {
            return;
        };
        let session = live.remove(index);
        let mut refused = self.host.refused.lock();
        refused.retain(|_, since| since.elapsed() < REFUSE_AFTER_DISCONNECT);
        refused.insert(session.public_key, Instant::now());
        session.end();
    }

    /// Unpairs a client and ends its sessions at once. It may ask to pair again right away, which
    /// clients don't do by themselves. False if it wasn't paired.
    pub fn revoke(&self, device_id: &str) -> Result<bool, HostError> {
        // First, because sessions that start look at it after they are listed as live.
        let was_paired = self.host.trust.remove_trusted(device_id)?;
        self.end_sessions(device_id);
        Ok(was_paired)
    }

    /// Unpairs a client, ends its sessions at once and refuses it without asking anyone, until
    /// [`unblock_client`](Self::unblock_client). Without a name, it is listed by its label.
    pub fn block_client(&self, device_id: &str, name: Option<String>) -> Result<(), HostError> {
        let blocked = self.host.trust.block(device_id, name);
        // Even if it could not be saved that the client is not paired any more.
        if self
            .host
            .trust
            .list_blocked()
            .iter()
            .any(|c| c.device_id == device_id)
        {
            self.end_sessions(device_id);
        }
        blocked
    }

    /// Lets a client ask to pair again. False if it wasn't blocked.
    pub fn unblock_client(&self, device_id: &str) -> Result<bool, HostError> {
        self.host.trust.unblock(device_id)
    }

    pub fn list_blocked_clients(&self) -> Vec<BlockedClient> {
        self.host.trust.list_blocked()
    }

    fn end_sessions(&self, device_id: &str) {
        let mut live = self.host.live.lock();
        let ended = live.extract_if(.., |l| {
            DeviceId::from_public_key(&l.public_key).to_string() == device_id
        });
        ended.for_each(Live::end);
    }

    /// Ends every session and waits until the port is free.
    pub async fn shutdown(mut self) {
        self.host.cancel.cancel();
        self.host.tasks.close();
        self.host.tasks.wait().await;
        if let Some(advertiser) = self.advertiser.take() {
            // Dropping it waits for the network.
            let _ = tokio::task::spawn_blocking(move || drop(advertiser)).await;
        }
    }
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        self.host.cancel.cancel();
    }
}

async fn listen(addr: SocketAddr) -> io::Result<TcpListener> {
    if !addr.ip().is_unspecified() {
        return TcpListener::bind(addr).await;
    }
    match listen_dual_stack(addr.port()) {
        // Falling back would hide that another program has the port.
        Err(e) if e.kind() != io::ErrorKind::AddrInUse => {
            log::warn!("listening on IPv4 only: {e}");
            TcpListener::bind((Ipv4Addr::UNSPECIFIED, addr.port())).await
        }
        result => result,
    }
}

/// `localhost` is `::1` first on Windows, where IPv6 sockets refuse IPv4 unless told otherwise.
fn listen_dual_stack(port: u16) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    // On Windows, address reuse would share the port with another program instead of failing.
    #[cfg(windows)]
    socket.set_exclusive_address(true)?;
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

async fn accept(host: Arc<Host>, listener: TcpListener, tls: TlsAcceptor, app: Router) {
    loop {
        let accepted = tokio::select! {
            _ = host.cancel.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((tcp, _)) => {
                let connection = serve(tcp, tls.clone(), app.clone());
                let cancel = host.cancel.clone();
                host.tasks
                    .spawn(async move { cancel.run_until_cancelled(connection).await });
            }
            Err(e) => {
                log::warn!("accepting a connection: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn serve(tcp: TcpStream, tls: TlsAcceptor, app: Router) {
    let _ = tcp.set_nodelay(true);
    let stream = match timeout(CONNECT_TIMEOUT, tls.accept(tcp)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => return log::debug!("TLS handshake: {e}"),
        Err(_) => return log::debug!("TLS handshake timed out"),
    };
    let mut http = auto::Builder::new(TokioExecutor::new()).http1_only();
    http.http1()
        .timer(TokioTimer::new())
        .header_read_timeout(CONNECT_TIMEOUT);
    let served = http
        .serve_connection_with_upgrades(TokioIo::new(stream), TowerToHyperService::new(app))
        .await;
    if let Err(e) = served {
        log::debug!("connection: {e}");
    }
}

async fn healthz(State(host): State<Arc<Host>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "device_id": host.identity.device_id().to_string(),
        "name": host.device_name,
        "os": std::env::consts::OS,
        "protocol_version": PROTOCOL_VERSION,
    }))
}

async fn websocket(State(host): State<Arc<Host>>, upgrade: WebSocketUpgrade) -> Response {
    // Taken now, so that a shutdown during the upgrade waits for the session too.
    let running = host.tasks.token();
    upgrade
        .max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            session::run(host, socket).await;
            drop(running);
        })
}
