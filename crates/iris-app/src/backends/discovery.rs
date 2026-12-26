//! Hosts on the local network, found over mDNS, and on the user's tailnet.

use std::collections::BTreeMap;
use std::future::pending;
use std::net::SocketAddr;
use std::time::Duration;

use iris_host::discovery::{DiscoveredHost, DiscoveryBrowser, DiscoveryEvent};
use iris_host::tailscale;
use iris_proto::auth::DeviceId;
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::{sleep, timeout};

use crate::integration::DiscoveredHostInfo;
use crate::state::{HostOs, TAILSCALE_SUFFIX};

const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const TAILSCALE_INTERVAL: Duration = Duration::from_secs(10);

/// A host that announced itself, and which of its addresses answered.
struct LanHost {
    host: DiscoveredHost,
    answering: Option<SocketAddr>,
}

/// Lists every host but this device.
pub fn watch(
    runtime: &Handle,
    own_id: Option<DeviceId>,
) -> Option<UnboundedReceiver<Vec<DiscoveredHostInfo>>> {
    // Some networks don't allow mDNS. Tailscale may still work there, now or later.
    let mut browser = DiscoveryBrowser::start().ok();
    let own_id = own_id.map(|id| id.to_string());
    let (lists, receiver) = mpsc::unbounded_channel();

    let (scans, mut scanned) = mpsc::channel(1);
    runtime.spawn(async move {
        while scans.send(tailscale::discover().await).await.is_ok() {
            sleep(TAILSCALE_INTERVAL).await;
        }
    });

    runtime.spawn(async move {
        let mut lan = BTreeMap::new();
        let mut tailnet = Vec::new();
        let mut shown = Vec::new();
        loop {
            let announced = async {
                match &browser {
                    Some(browser) => browser.next().await,
                    None => pending().await,
                }
            };
            tokio::select! {
                _ = lists.closed() => return,
                event = announced => match event {
                    Some(DiscoveryEvent::Found(host)) => {
                        if Some(&host.device_id) == own_id.as_ref() {
                            continue;
                        }
                        let answering = answering(&host).await;
                        lan.insert(host.device_id.clone(), LanHost { host, answering });
                    }
                    Some(DiscoveryEvent::Lost { device_id }) => {
                        lan.remove(&device_id);
                    }
                    None => browser = None,
                },
                Some(hosts) = scanned.recv() => {
                    tailnet = hosts;
                    tailnet.retain(|host| Some(&host.device_id) != own_id.as_ref());
                    // A device that left the LAN stays announced for a while.
                    for host in &tailnet {
                        if let Some(known) = lan.get_mut(&host.device_id) {
                            known.answering = answering(&known.host).await;
                        }
                    }
                }
            }
            let list = merge(&lan, &tailnet);
            if list != shown {
                shown.clone_from(&list);
                if lists.send(list).is_err() {
                    return;
                }
            }
        }
    });
    Some(receiver)
}

/// Lists each host once, over Tailscale only if it doesn't answer on the LAN.
fn merge(lan: &BTreeMap<String, LanHost>, tailnet: &[DiscoveredHost]) -> Vec<DiscoveredHostInfo> {
    let mut hosts = BTreeMap::new();
    for host in tailnet {
        if let Some(address) = addresses(host).next() {
            let mut info = describe(host.clone(), address);
            info.name.push_str(TAILSCALE_SUFFIX);
            hosts.insert(&host.device_id, info);
        }
    }
    for (id, LanHost { host, answering }) in lan {
        if answering.is_none() && hosts.contains_key(id) {
            continue;
        }
        // One that doesn't answer still shows.
        if let Some(address) = answering.or_else(|| addresses(host).next()) {
            hosts.insert(id, describe(host.clone(), address));
        }
    }
    hosts.into_values().collect()
}

fn addresses(host: &DiscoveredHost) -> impl Iterator<Item = SocketAddr> + '_ {
    host.addresses.iter().map(|ip| (*ip, host.port).into())
}

/// The first address that answers, because hosts also announce those of virtual networks that
/// only they can reach.
async fn answering(host: &DiscoveredHost) -> Option<SocketAddr> {
    for address in addresses(host) {
        if let Ok(Ok(_)) = timeout(PROBE_TIMEOUT, TcpStream::connect(address)).await {
            return Some(address);
        }
    }
    None
}

fn describe(host: DiscoveredHost, address: SocketAddr) -> DiscoveredHostInfo {
    DiscoveredHostInfo {
        // Names are optional in announcements.
        name: if host.name.is_empty() {
            host.device_id
        } else {
            host.name
        },
        os: match host.os.as_str() {
            "macos" => Some(HostOs::MacOs),
            "windows" => Some(HostOs::Windows),
            _ => None,
        },
        address: address.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    fn host(id: &str, ips: &[&str], port: u16) -> DiscoveredHost {
        DiscoveredHost {
            device_id: id.into(),
            name: String::new(),
            os: "macos".into(),
            addresses: ips.iter().map(|ip| ip.parse().unwrap()).collect(),
            port,
        }
    }

    #[tokio::test]
    async fn the_address_that_answers_is_listed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // The first is reserved for documentation, so nothing answers there.
        let mut host = host("ID", &["192.0.2.1", "127.0.0.1"], port);
        let address = answering(&host).await.unwrap();
        assert_eq!(
            describe(host.clone(), address),
            DiscoveredHostInfo {
                name: "ID".into(),
                os: Some(HostOs::MacOs),
                address: format!("127.0.0.1:{port}"),
            }
        );

        host.addresses.pop();
        assert_eq!(answering(&host).await, None);
    }

    #[test]
    fn hosts_on_both_networks_are_listed_once() {
        let lan = |id: &str, answers: bool| {
            let host = host(id, &["192.168.0.2"], 7890);
            let answering = addresses(&host).next().filter(|_| answers);
            (id.to_owned(), LanHost { host, answering })
        };
        let lan = [
            lan("both", true),
            lan("lan", true),
            lan("left", false),
            lan("silent", false),
        ]
        .into();
        let tailnet = ["both", "far", "left"].map(|id| host(id, &["100.64.0.2"], 7890));
        let listed = |tailnet: &[DiscoveredHost]| -> Vec<_> {
            let hosts = merge(&lan, tailnet).into_iter();
            hosts.map(|h| format!("{} {}", h.name, h.address)).collect()
        };
        assert_eq!(
            listed(&tailnet),
            [
                "both 192.168.0.2:7890",
                "far (Tailscale) 100.64.0.2:7890",
                "lan 192.168.0.2:7890",
                "left (Tailscale) 100.64.0.2:7890",
                "silent 192.168.0.2:7890",
            ]
        );
        // A tailnet host is gone with the next scan that doesn't find it.
        assert!(!listed(&tailnet[..1]).iter().any(|h| h.starts_with("far")));
    }
}
