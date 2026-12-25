//! Hosts on the local network, found over mDNS.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use iris_host::discovery::{DiscoveredHost, DiscoveryBrowser, DiscoveryEvent};
use iris_proto::auth::DeviceId;
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::timeout;

use crate::integration::DiscoveredHostInfo;
use crate::state::HostOs;

const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Lists every host but this device. `None` if the network cannot be searched.
pub fn watch(
    runtime: &Handle,
    own_id: Option<DeviceId>,
) -> Option<UnboundedReceiver<Vec<DiscoveredHostInfo>>> {
    let browser = DiscoveryBrowser::start().ok()?;
    let own_id = own_id.map(|id| id.to_string());
    let (lists, receiver) = mpsc::unbounded_channel();
    runtime.spawn(async move {
        let mut hosts = BTreeMap::new();
        while let Some(event) = browser.next().await {
            match event {
                DiscoveryEvent::Found(host) if Some(&host.device_id) == own_id.as_ref() => continue,
                DiscoveryEvent::Found(host) => {
                    let Some(address) = reachable(&host).await else {
                        continue;
                    };
                    hosts.insert(host.device_id.clone(), describe(host, address));
                }
                DiscoveryEvent::Lost { device_id } => {
                    hosts.remove(&device_id);
                }
            }
            if lists.send(hosts.values().cloned().collect()).is_err() {
                return;
            }
        }
    });
    Some(receiver)
}

/// The first address that answers, because hosts also announce those of virtual networks that
/// only they can reach. If none does, the first one, so that the host still shows.
async fn reachable(host: &DiscoveredHost) -> Option<SocketAddr> {
    let addresses = || host.addresses.iter().map(|ip| (*ip, host.port).into());
    for address in addresses() {
        if let Ok(Ok(_)) = timeout(PROBE_TIMEOUT, TcpStream::connect(address)).await {
            return Some(address);
        }
    }
    addresses().next()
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

    #[tokio::test]
    async fn the_address_that_answers_is_listed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut host = DiscoveredHost {
            device_id: "ID".into(),
            name: String::new(),
            os: "macos".into(),
            // The first is reserved for documentation, so nothing answers there.
            addresses: ["192.0.2.1", "127.0.0.1"]
                .map(|ip| ip.parse().unwrap())
                .into(),
            port,
        };
        let address = reachable(&host).await.unwrap();
        assert_eq!(
            describe(host.clone(), address),
            DiscoveredHostInfo {
                name: "ID".into(),
                os: Some(HostOs::MacOs),
                address: format!("127.0.0.1:{port}"),
            }
        );

        host.addresses.pop();
        assert_eq!(reachable(&host).await, Some(([192, 0, 2, 1], port).into()));
        host.addresses.clear();
        assert_eq!(reachable(&host).await, None);
    }
}
