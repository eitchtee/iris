//! The app's client, host and file backends talking to each other on this machine.

use std::net::Ipv4Addr;
use std::time::Duration;

use iris_app::backends::files::HttpFiles;
use iris_app::backends::host::{HostBridge, HostSettings};
use iris_app::client::{ClientCommand, ClientEvent, ConnectOptions, IrisClient};
use iris_app::integration::{FileSession, FileTransferBridge, HostBackendBridge};
use iris_app::state::{HostEvent, PeerInfo};
use iris_app::views::files_drawer::{FileEntry, FileTransferEvent, FileTransferRequest, Listing};
use iris_app::Store;
use iris_host::FileAccess;
use iris_proto::auth::DeviceIdentity;
use iris_proto::protocol::Capabilities;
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
