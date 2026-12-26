//! The app's client, host and file backends talking to each other on this machine.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use iris_app::backends::decoder::{self, hevc_decode_available};
use iris_app::backends::files::HttpFiles;
use iris_app::backends::host::{HostBridge, HostSettings};
use iris_app::client::{ClientCommand, ClientEvent, ConnectOptions, IrisClient};
use iris_app::integration::{FileSession, FileTransferBridge, HostBackendBridge};
use iris_app::state::{HostEvent, PeerInfo};
use iris_app::views::files_drawer::{FileEntry, FileTransferEvent, FileTransferRequest, Listing};
use iris_app::Store;
use iris_host::trust::{load_or_create_identity, TrustStore};
use iris_host::{
    control_ipc, FileAccess, FrameSource, HostBackend, HostConfig, HostServer, SessionPermissions,
    StubBackend,
};
use iris_proto::auth::DeviceIdentity;
use iris_proto::frame::BinaryFrame;
use iris_proto::protocol::{Capabilities, DisplayInfo, VideoCodec};
use iris_voxl::encoder_trait::hevc_encode_available;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Skips to the first event that `pick` takes.
async fn until<E: std::fmt::Debug, T>(
    mut next: impl AsyncFnMut() -> Option<E>,
    pick: impl Fn(E) -> Option<T>,
) -> T {
    let wait = async {
        loop {
            if let Some(found) = pick(next().await.expect("the events ended")) {
                return found;
            }
        }
    };
    timeout(Duration::from_secs(20), wait)
        .await
        .expect("the event never came")
}

macro_rules! until {
    ($events:expr, $pattern:pat $(if $guard:expr)? => $value:expr) => {
        until(async || $events.recv().await, |event| match event {
            $pattern $(if $guard)? => Some($value),
            _ => None,
        })
        .await
    };
}

fn connect(port: u16, identity: &DeviceIdentity) -> (IrisClient, mpsc::Receiver<ClientEvent>) {
    let (sender, events) = mpsc::channel(64);
    let options = ConnectOptions {
        address: format!("127.0.0.1:{port}"),
        identity: identity.clone(),
        device_name: "laptop".into(),
        pinned_cert: None,
    };
    (
        IrisClient::connect(&Handle::current(), options, sender),
        events,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_transfer_files_and_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("app"));
    let shown_id = store.load_or_create_identity().unwrap().device_id();
    let files_root = dir.path().join("shared");
    let bridge = HostBridge::new(
        &Handle::current(),
        HostSettings {
            data_dir: store.dir().into(),
            service_dir: None,
            files: FileAccess::Jailed(files_root.clone()),
            ip: Ipv4Addr::LOCALHOST.into(),
        },
    );
    let (sender, mut host) = mpsc::unbounded_channel();
    bridge.subscribe(sender);
    until!(host, HostEvent::TrustedClients(trusted) if trusted.is_empty() => ());
    bridge.start(0);
    let port = until!(host, HostEvent::Listening { port } => port);

    // A client that gives up takes its request with it.
    let laptop = DeviceIdentity::generate();
    let peer = PeerInfo {
        name: "laptop".into(),
        public_key: laptop.public_key(),
    };
    let (client, _events) = connect(port, &laptop);
    until!(host, HostEvent::PairingRequested(asked) if asked == peer => ());
    drop(client);
    until!(host, HostEvent::PairingCancelled { public_key } if public_key == peer.public_key => ());

    let (client, mut events) = connect(port, &laptop);
    let host_id = until!(events, ClientEvent::AwaitingApproval { host_id, .. } => host_id);
    assert_eq!(host_id, shown_id, "the host has the identity the UI shows");
    until!(host, HostEvent::PairingRequested(asked) if asked == peer => ());
    bridge.decide_pairing(peer.public_key, true);
    let connected = until!(events, ClientEvent::Connected(host) => host);
    assert!(connected.capabilities.contains(Capabilities::FILE_TRANSFER));
    until!(host, HostEvent::Viewers(1) => ());
    until!(host, HostEvent::TrustedClients(trusted) if trusted == [peer.clone()] => ());

    // Keeps the session's channel moving.
    let ended = tokio::spawn(async move { while events.recv().await.is_some() {} });

    let session = FileSession {
        address: format!("127.0.0.1:{port}"),
        cert_sha256: connected.cert_sha256,
        token: connected.session_token.expect("a token"),
    };
    let http = HttpFiles::new(Handle::current());
    let (sender, mut files) = mpsc::unbounded_channel();
    let request = http.open(session.clone(), sender);

    // Large enough that a refusal arrives in the middle of the upload.
    let content: Vec<u8> = (0..8_000_000u32).map(|i| (i % 251) as u8).collect();
    let local = dir.path().join("a & b+ç.bin");
    std::fs::write(&local, &content).unwrap();
    std::fs::create_dir(files_root.join("sub folder")).unwrap();
    let folder = "sub folder".to_owned();
    let upload = || FileTransferRequest::Upload {
        from: local.clone(),
        to_folder: folder.clone(),
    };
    request(upload());
    let total = until!(files, FileTransferEvent::Started { total_bytes, .. } => total_bytes);
    assert_eq!(total, content.len() as u64);
    until!(files, FileTransferEvent::Ended { result, .. } => result).unwrap();
    // Repeated, because a body sent despite the refusal only sometimes hides it.
    for _ in 0..50 {
        request(upload());
        let refused = until!(files, FileTransferEvent::Ended { result, .. } => result);
        let conflict = "The host already has a file with this name";
        assert_eq!(refused, Err(conflict.into()));

        request(FileTransferRequest::Upload {
            from: local.clone(),
            to_folder: "..".into(),
        });
        let refused = until!(files, FileTransferEvent::Ended { result, .. } => result);
        let outside = "The host refused: outside the shared folder";
        assert_eq!(refused, Err(outside.into()));
    }
    // Has no body for the host to ask for.
    let empty = dir.path().join("empty");
    std::fs::write(&empty, "").unwrap();
    request(FileTransferRequest::Upload {
        from: empty,
        to_folder: ".".into(),
    });
    until!(files, FileTransferEvent::Ended { result, .. } => result).unwrap();
    // Dropping files can also drop folders.
    request(FileTransferRequest::Upload {
        from: dir.path().into(),
        to_folder: folder.clone(),
    });
    let refused = until!(files, FileTransferEvent::Ended { result, .. } => result);
    assert_eq!(refused, Err("Folders cannot be uploaded".into()));

    request(FileTransferRequest::List(folder.clone()));
    let entry = FileEntry {
        name: "a & b+ç.bin".into(),
        path: "sub folder/a & b+ç.bin".into(),
        is_dir: false,
        size: total,
    };
    let listed = until!(files, FileTransferEvent::Listed { path, listing } => (path, listing));
    let listing = Listing {
        current_path: folder.clone(),
        parent_path: Some(".".into()),
        shortcuts: vec![],
        entries: vec![entry.clone()],
    };
    assert_eq!(listed, (folder.clone(), Ok(listing)));

    let downloads = tempfile::tempdir().unwrap();
    let taken = downloads.path().join(&entry.name);
    std::fs::write(&taken, "mine").unwrap();
    let download = |path: String| FileTransferRequest::Download {
        from: FileEntry {
            path,
            ..entry.clone()
        },
        to_folder: downloads.path().into(),
    };
    request(download(entry.path.clone()));
    let saved = until!(files, FileTransferEvent::Ended { result, .. } => result).unwrap();
    let copy = downloads.path().join("a & b+ç (1).bin");
    assert_eq!(saved, copy.display().to_string());
    assert!(std::fs::read(&copy).unwrap() == content);
    assert_eq!(std::fs::read(&taken).unwrap(), b"mine");
    request(download("missing".into()));
    let missing = until!(files, FileTransferEvent::Ended { result, .. } => result);
    assert_eq!(missing, Err("The host refused: not found".into()));
    let left = std::fs::read_dir(downloads.path()).unwrap().count();
    assert_eq!(left, 2, "a failed download leaves nothing");

    // Another certificate must never see the token.
    let (sender, mut wrong) = mpsc::unbounded_channel();
    let request_wrong = http.open(
        FileSession {
            cert_sha256: [0; 32],
            ..session
        },
        sender,
    );
    request_wrong(FileTransferRequest::List(String::new()));
    let listed = until!(wrong, FileTransferEvent::Listed { listing, .. } => listing);
    assert!(listed.is_err());

    bridge.revoke(peer.public_key);
    until!(host, HostEvent::TrustedClients(trusted) if trusted.is_empty() => ());
    timeout(Duration::from_secs(10), ended)
        .await
        .expect("the revoked client stays connected")
        .unwrap();
    until!(host, HostEvent::Viewers(0) => ());
    request(FileTransferRequest::List(String::new()));
    let listed = until!(files, FileTransferEvent::Listed { listing, .. } => listing);
    let no_session = "The host refused: no such session";
    assert_eq!(listed, Err(no_session.into()));
    request(upload());
    let refused = until!(files, FileTransferEvent::Ended { result, .. } => result);
    assert_eq!(refused, Err(no_session.into()));

    client.send(ClientCommand::Disconnect);
    bridge.stop();
    until!(host, HostEvent::Stopped => ());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_app_decides_for_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let [app_dir, service_dir] = ["app", "service"].map(|name| dir.path().join(name));
    let bridge = HostBridge::new(
        &Handle::current(),
        HostSettings {
            data_dir: app_dir.clone(),
            service_dir: Some(service_dir.clone()),
            files: FileAccess::Jailed(dir.path().into()),
            ip: Ipv4Addr::LOCALHOST.into(),
        },
    );
    let (sender, mut host) = mpsc::unbounded_channel();
    bridge.subscribe(sender);

    // Starts after the app.
    let (pairing, prompts) = mpsc::channel(8);
    let (session_events, sessions) = mpsc::unbounded_channel();
    let mut config = HostConfig::new(service_dir.clone(), pairing);
    config.bind_addr = (Ipv4Addr::LOCALHOST, 0).into();
    config.sessions = Some(session_events);
    config.files = FileAccess::Jailed(dir.path().join("files"));
    config.backend = Arc::new(StubBackend);
    load_or_create_identity(&service_dir).unwrap();
    let laptop = DeviceIdentity::generate();
    let tablet = DeviceIdentity::generate();
    let trust = TrustStore::load(&service_dir).unwrap();
    trust.add_trusted(&tablet.public_key(), "tablet").unwrap();
    let service = HostServer::start(config).await.unwrap();
    let port = service.status().bind_addr.port();
    let service = tokio::spawn({
        let dir = service_dir.clone();
        async move { control_ipc::serve(&service, &dir, prompts, sessions, false).await }
    });

    let (_revoked, mut tablet_events) = connect(port, &tablet);
    let revoked = tokio::spawn(async move { while tablet_events.recv().await.is_some() {} });
    let session = until!(host, HostEvent::SessionStarted(session) => session);
    assert_eq!(session.device_name, "tablet");

    let (_laptop, mut events) = connect(port, &laptop);
    let peer = PeerInfo {
        name: "laptop".into(),
        public_key: laptop.public_key(),
    };
    until!(host, HostEvent::PairingRequested(asked) if asked == peer => ());
    // The app itself does not share, which changes nothing here.
    bridge.stop();
    bridge.decide_pairing(peer.public_key, true);
    until!(host, HostEvent::TrustedClients(trusted) if trusted == [peer.clone()] => ());
    until!(events, ClientEvent::Connected(_) => ());
    let trust = TrustStore::load(&service_dir).unwrap();
    assert!(trust.is_trusted(&laptop.public_key()));
    let session = until!(host, HostEvent::SessionStarted(session) => session);
    assert_eq!(session.device_name, "laptop");

    let ended = tokio::spawn(async move { while events.recv().await.is_some() {} });
    let permissions = SessionPermissions {
        input: false,
        ..session.permissions
    };
    bridge.set_session_permissions(session.session_id, permissions);
    bridge.disconnect_session(session.session_id);
    until!(host, HostEvent::SessionEnded(id) if id == session.session_id => ());
    timeout(Duration::from_secs(20), ended)
        .await
        .expect("still connected")
        .unwrap();

    bridge.rename(peer.public_key, "work laptop".into());
    bridge.revoke(tablet.public_key());
    until!(host, HostEvent::SessionEnded(_) => ());
    timeout(Duration::from_secs(20), revoked)
        .await
        .expect("the revoked client keeps coming back")
        .unwrap();
    let trust = TrustStore::load(&service_dir).unwrap();
    let names: Vec<_> = trust.list_trusted().into_iter().map(|c| c.label).collect();
    assert_eq!(names, ["work laptop"]);
    let (_tablet, _events) = connect(port, &tablet);
    until!(host, HostEvent::PairingRequested(asked) if asked.public_key == tablet.public_key() => ());
    bridge.decide_pairing(tablet.public_key(), true);
    until!(host, HostEvent::SessionStarted(_) => ());

    // The tablet's session goes with the service.
    service.abort();
    until!(host, HostEvent::SessionEnded(_) => ());
}

/// One grey display, encoded for real.
struct GreyDisplay;

impl HostBackend for GreyDisplay {
    fn capabilities(&self) -> Capabilities {
        Capabilities::HEVC
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, String> {
        Ok(vec![DisplayInfo {
            id: "grey".into(),
            name: "Grey".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_factor: 1.0,
            is_primary: true,
        }])
    }

    fn open_display(&self, display: &DisplayInfo) -> Result<Box<dyn FrameSource>, String> {
        StubBackend.open_display(display)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_codec_switches_while_the_video_goes_on() {
    if !hevc_encode_available() || !hevc_decode_available() {
        println!("skipped: this computer has no HEVC hardware");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let laptop = DeviceIdentity::generate();
    load_or_create_identity(dir.path()).unwrap();
    let trust = TrustStore::load(dir.path()).unwrap();
    trust.add_trusted(&laptop.public_key(), "laptop").unwrap();
    let (pairing, _prompts) = mpsc::channel(1);
    let mut config = HostConfig::new(dir.path().into(), pairing);
    config.bind_addr = (Ipv4Addr::LOCALHOST, 0).into();
    config.files = FileAccess::Jailed(dir.path().join("files"));
    config.backend = Arc::new(GreyDisplay);
    let host = HostServer::start(config).await.unwrap();

    let (client, mut events) = connect(host.status().bind_addr.port(), &laptop);
    let connected = until!(events, ClientEvent::Connected(host) => host);
    assert!(connected.capabilities.contains(Capabilities::HEVC));

    let mut decoder = decoder::factory()().unwrap();
    for wanted in [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Hevc] {
        client.send(ClientCommand::SetVideoCodec(wanted));
        let (mut shown, mut reported) = (0, false);
        while shown < 10 || !reported {
            let event = until!(
                events,
                event @ (ClientEvent::VideoFrame(_) | ClientEvent::StreamStats(_)) => event
            );
            let frame = match event {
                ClientEvent::VideoFrame(frame) => frame,
                ClientEvent::StreamStats(stats) => {
                    reported |= stats.codec == wanted;
                    continue;
                }
                _ => unreachable!(),
            };
            let BinaryFrame::Video { codec, .. } = frame else {
                unreachable!()
            };
            let picture = decoder.receive(frame);
            let picture = picture.unwrap_or_else(|error| panic!("{codec:?}: {error:?}"));
            let picture = picture.expect("a picture for every frame");
            assert_eq!((picture.width, picture.height), (1280, 720));
            let grey = &picture.bgra[picture.bgra.len() / 2..][..3];
            assert!(grey.iter().all(|c| c.abs_diff(130) <= 4), "{grey:?}");
            shown += usize::from(codec == wanted);
        }
    }
    client.send(ClientCommand::Disconnect);
}
