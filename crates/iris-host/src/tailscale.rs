//! Finding hosts on the user's tailnet, which does not carry the multicast that mDNS needs.
//!
//! The `tailscale` CLI lists the devices, and those that answer `/healthz` as Iris are hosts.
//! As with mDNS, nothing a device says here is authenticated.

use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use iris_proto::protocol::PROTOCOL_VERSION;
use serde::Deserialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::{
    rustls::{
        self,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::CryptoProvider,
        pki_types::{CertificateDer, ServerName, UnixTime},
        DigitallySignedStruct, SignatureScheme,
    },
    TlsConnector,
};

use crate::{clean_name, discovery::DiscoveredHost};

/// Devices don't tell which port they share on, so only the default one is tried.
const PORT: u16 = 7890;
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const MAX_PROBES: usize = 16;
const MAX_RESPONSE: u64 = 16 << 10;
const CLI_TIMEOUT: Duration = Duration::from_secs(5);

/// Tried in this order.
const CLI: &[&str] = if cfg!(windows) {
    &[
        "tailscale",
        r"C:\Program Files\Tailscale\tailscale.exe",
        r"C:\Program Files (x86)\Tailscale\tailscale.exe",
    ]
} else if cfg!(target_os = "macos") {
    &[
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/usr/local/bin/tailscale",
        "/opt/homebrew/bin/tailscale",
    ]
} else {
    &["tailscale"]
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscalePeer {
    pub hostname: String,
    /// Named as in [`std::env::consts::OS`].
    pub os: String,
    /// IPv4 first: hosts listen on it by default.
    pub ips: Vec<IpAddr>,
}

/// The hosts on the tailnet right now. Empty if Tailscale is missing or not connected.
pub async fn discover() -> Vec<DiscoveredHost> {
    let Some(status) = status_json().await else {
        return Vec::new();
    };
    match parse_status_json(&status) {
        Ok(peers) => probe_all(peers).await,
        Err(e) => {
            log::debug!("tailscale status: {e}");
            Vec::new()
        }
    }
}

async fn status_json() -> Option<String> {
    for program in CLI {
        let mut command = Command::new(program);
        command
            .args(["status", "--json"])
            // Without it, the program inside the macOS app may open its window instead.
            .env("TAILSCALE_BE_CLI", "1")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        match timeout(CLI_TIMEOUT, command.output()).await {
            Ok(Ok(output)) => return String::from_utf8(output.stdout).ok(),
            // Not installed there.
            Ok(Err(_)) => {}
            Err(_) => return None,
        }
    }
    None
}

/// The online peers in the output of `tailscale status --json`, without this device.
pub fn parse_status_json(json: &str) -> Result<Vec<TailscalePeer>, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Status {
        backend_state: String,
        peer: Option<BTreeMap<String, Peer>>,
    }

    #[derive(Default, Deserialize)]
    #[serde(rename_all = "PascalCase", default)]
    struct Peer {
        host_name: String,
        #[serde(rename = "DNSName")]
        dns_name: String,
        #[serde(rename = "OS")]
        os: String,
        online: bool,
        #[serde(rename = "TailscaleIPs")]
        ips: Option<Vec<IpAddr>>,
    }

    let status: Status = serde_json::from_str(json).map_err(|e| e.to_string())?;
    if status.backend_state != "Running" {
        return Ok(Vec::new());
    }
    let peers = status.peer.unwrap_or_default().into_values();
    Ok(peers
        .filter(|peer| peer.online)
        .map(|peer| {
            let mut ips = peer.ips.unwrap_or_default();
            ips.sort();
            TailscalePeer {
                hostname: match peer.host_name.as_str() {
                    // Android devices all call themselves localhost.
                    "" | "localhost" => peer.dns_name.split('.').next().unwrap_or_default().into(),
                    _ => peer.host_name,
                },
                os: peer.os.to_lowercase(),
                ips,
            }
        })
        .collect())
}

async fn probe_all(peers: Vec<TailscalePeer>) -> Vec<DiscoveredHost> {
    let Some(tls) = connector() else {
        return Vec::new();
    };
    let slots = Arc::new(Semaphore::new(MAX_PROBES));
    let mut probes = JoinSet::new();
    for peer in peers {
        let (tls, slots) = (tls.clone(), slots.clone());
        probes.spawn(async move {
            let _slot = slots.acquire_owned().await.ok()?;
            let any_address = async {
                for ip in peer.ips {
                    if let Some(host) = healthz(&tls, (ip, PORT).into()).await {
                        return Some(host);
                    }
                }
                None
            };
            timeout(PROBE_TIMEOUT, any_address).await.ok()?
        });
    }
    let mut hosts = Vec::new();
    while let Some(probe) = probes.join_next().await {
        hosts.extend(probe.ok().flatten());
    }
    hosts
}

/// What the host at `address` says about itself, if there is one that this version can talk to.
async fn healthz(tls: &TlsConnector, address: SocketAddr) -> Option<DiscoveredHost> {
    #[derive(Deserialize)]
    struct Health {
        device_id: String,
        name: String,
        os: String,
        protocol_version: u32,
    }

    let tcp = TcpStream::connect(address).await.ok()?;
    let name = ServerName::from(address.ip());
    let mut stream = tls.connect(name, tcp).await.ok()?;
    let request = format!("GET /healthz HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.ok()?;
    let mut response = Vec::new();
    // The host may close without a TLS goodbye; a cut-off response doesn't parse.
    let _ = stream.take(MAX_RESPONSE).read_to_end(&mut response).await;
    let response = String::from_utf8(response).ok()?;
    let (head, body) = response.split_once("\r\n\r\n")?;
    if head.split(' ').nth(1) != Some("200") {
        return None;
    }
    let health: Health = serde_json::from_str(body).ok()?;
    (health.protocol_version == PROTOCOL_VERSION).then(|| DiscoveredHost {
        device_id: health.device_id,
        name: clean_name(&health.name),
        os: clean_name(&health.os),
        addresses: vec![address.ip()],
        port: address.port(),
    })
}

fn connector() -> Option<TlsConnector> {
    // Deprecated for lacking post-quantum key exchange; the alternative needs a C toolchain.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    Some(Arc::new(config).into())
}

/// Only for probes, which send nothing secret and whose answers are not trusted. Sessions pin
/// the host's certificate.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use tokio::{net::TcpListener, sync::mpsc};

    use super::*;
    use crate::{HostConfig, HostServer, StubBackend};

    #[test]
    fn online_peers_are_listed_without_this_device() {
        let json = r#"{
            "BackendState": "Running",
            "Self": {"HostName": "Me", "OS": "windows", "Online": true, "TailscaleIPs": ["100.64.0.1"]},
            "Peer": {
                "nodekey:a": {"HostName": "Desk", "DNSName": "desk.tail1.ts.net.", "OS": "windows",
                    "Online": true, "TailscaleIPs": ["fd7a:115c:a1e0::2", "100.64.0.2"]},
                "nodekey:b": {"HostName": "Zephyr", "DNSName": "zephyr.tail1.ts.net.", "OS": "macOS",
                    "Online": true, "TailscaleIPs": ["100.64.0.3"]},
                "nodekey:c": {"HostName": "Asleep", "OS": "linux", "Online": false,
                    "TailscaleIPs": ["100.64.0.4"]},
                "nodekey:d": {"HostName": "localhost", "DNSName": "tablet.tail1.ts.net.",
                    "OS": "android", "Online": true, "TailscaleIPs": null}
            }
        }"#;
        let peer = |hostname: &str, os: &str, ips: &[&str]| TailscalePeer {
            hostname: hostname.into(),
            os: os.into(),
            ips: ips.iter().map(|ip| ip.parse().unwrap()).collect(),
        };
        assert_eq!(
            parse_status_json(json).unwrap(),
            [
                peer("Desk", "windows", &["100.64.0.2", "fd7a:115c:a1e0::2"]),
                peer("Zephyr", "macos", &["100.64.0.3"]),
                peer("tablet", "android", &[]),
            ]
        );
    }

    #[test]
    fn a_disconnected_tailscale_has_no_peers() {
        let stopped = r#"{"BackendState": "Stopped", "Peer": {
            "nodekey:a": {"HostName": "Desk", "Online": true, "TailscaleIPs": ["100.64.0.2"]}}}"#;
        assert_eq!(parse_status_json(stopped), Ok(Vec::new()));
        let alone = r#"{"BackendState": "Running", "Peer": null}"#;
        assert_eq!(parse_status_json(alone), Ok(Vec::new()));
    }

    #[test]
    fn malformed_status_is_an_error() {
        for json in [
            "",
            "Tailscale is stopped.",
            "{}",
            r#"{"BackendState": "Run"#,
        ] {
            assert!(parse_status_json(json).is_err(), "{json}");
        }
    }

    #[tokio::test]
    async fn only_hosts_answer_probes() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = HostConfig::new(dir.path().into(), mpsc::channel(1).0);
        config.bind_addr = ([127, 0, 0, 1], 0).into();
        config.device_name = "Desk".into();
        config.backend = Arc::new(StubBackend);
        let host = HostServer::start(config).await.unwrap();
        let status = host.status();
        let tls = connector().unwrap();
        assert_eq!(
            healthz(&tls, status.bind_addr).await,
            Some(DiscoveredHost {
                device_id: status.device_id,
                name: "Desk".into(),
                os: std::env::consts::OS.into(),
                addresses: vec![status.bind_addr.ip()],
                port: status.bind_addr.port(),
            })
        );
        host.shutdown().await;

        // Something else that listens, and then nothing at all.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let other = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let _ = tcp.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        });
        let probe = || timeout(PROBE_TIMEOUT, healthz(&tls, address));
        assert_eq!(probe().await, Ok(None));
        other.await.unwrap();
        assert!(!matches!(probe().await, Ok(Some(_))));
    }

    #[tokio::test]
    #[ignore = "needs a connected Tailscale"]
    async fn the_installed_tailscale_is_understood() {
        let status = status_json().await.expect("no Tailscale");
        println!("{:#?}", parse_status_json(&status).unwrap());
        println!("{:#?}", discover().await);
    }
}
