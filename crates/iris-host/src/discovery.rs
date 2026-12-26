//! Finding hosts on the local network over mDNS.
//!
//! Announcements are not authenticated: anyone on the network can claim any ID or name. Only
//! the TLS certificate and the pairing handshake prove who a host is.

use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use iris_proto::protocol::PROTOCOL_VERSION;
use mdns_sd::{Receiver, ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::{clean_name, HostError};

const SERVICE: &str = "_iris._tcp.local.";

/// Announces a host until dropped.
pub struct HostAdvertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl HostAdvertiser {
    pub fn start(device_id: &str, name: &str, port: u16) -> Result<Self, HostError> {
        let properties = [
            ("id", device_id),
            ("name", &clean_name(name)),
            ("os", std::env::consts::OS),
            ("proto", &PROTOCOL_VERSION.to_string()),
        ];
        // The ID also names the service and its address record, so that hosts with the same
        // computer name don't clash.
        let hostname = format!("iris-{}.local.", device_id.to_lowercase());
        let service = ServiceInfo::new(SERVICE, device_id, &hostname, "", port, &properties[..])?
            .enable_addr_auto();
        let fullname = service.get_fullname().to_string();
        let daemon = ServiceDaemon::new()?;
        let advertiser = Self { daemon, fullname };
        advertiser.daemon.register(service)?;
        Ok(advertiser)
    }
}

impl Drop for HostAdvertiser {
    fn drop(&mut self) {
        // The goodbye packet has to be out before the daemon stops.
        if let Ok(done) = self.daemon.unregister(&self.fullname) {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }
        let _ = self.daemon.shutdown();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHost {
    pub device_id: String,
    pub name: String,
    pub os: String,
    /// Worth trying in this order.
    pub addresses: Vec<IpAddr>,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    /// A new host, or new details of a known one.
    Found(DiscoveredHost),
    Lost {
        device_id: String,
    },
}

/// Watches for hosts until dropped.
pub struct DiscoveryBrowser {
    daemon: ServiceDaemon,
    events: Receiver<ServiceEvent>,
}

impl DiscoveryBrowser {
    pub fn start() -> Result<Self, HostError> {
        let daemon = ServiceDaemon::new()?;
        let events = daemon.browse(SERVICE)?;
        Ok(Self { daemon, events })
    }

    /// The next event, or `None` once discovery has stopped. Works on any async runtime.
    pub async fn next(&self) -> Option<DiscoveryEvent> {
        loop {
            match self.events.recv_async().await.ok()? {
                ServiceEvent::ServiceResolved(service) => {
                    if let Some(host) = describe(&service) {
                        return Some(DiscoveryEvent::Found(host));
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    if let Some(id) = instance(&fullname) {
                        return Some(DiscoveryEvent::Lost {
                            device_id: id.into(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

impl Drop for DiscoveryBrowser {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

fn instance(fullname: &str) -> Option<&str> {
    fullname.strip_suffix(SERVICE)?.strip_suffix('.')
}

/// Whether the address is from the ranges that Tailscale assigns.
fn is_tailscale(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => matches!(v4.octets(), [100, 64..=127, ..]),
        IpAddr::V6(v6) => matches!(v6.segments(), [0xfd7a, 0x115c, 0xa1e0, ..]),
    }
}

/// Where clients may reach a host that listens on `bound`, as `host:port` and best first.
pub(crate) fn reachable_addresses(bound: SocketAddr) -> Vec<String> {
    let ips = if bound.ip().is_unspecified() {
        let interfaces = if_addrs::get_if_addrs().unwrap_or_else(|e| {
            log::warn!("cannot list this device's addresses: {e}");
            Vec::new()
        });
        let up = interfaces
            .iter()
            .filter(|i| i.oper_status != if_addrs::IfOperStatus::Down);
        up.map(|i| i.ip()).collect()
    } else {
        vec![bound.ip()]
    };
    lasting(ips)
        .into_iter()
        .map(|ip| SocketAddr::new(ip, bound.port()).to_string())
        .collect()
}

/// The addresses worth remembering, the LAN's before Tailscale's. IPv6 is left out, because
/// providers and privacy extensions keep changing it.
fn lasting(mut ips: Vec<IpAddr>) -> Vec<IpAddr> {
    ips.retain(|ip| match ip {
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
        IpAddr::V6(_) => false,
    });
    ips.sort_by_key(|ip| (is_tailscale(ip), *ip));
    ips.dedup();
    ips
}

/// `None` for services that aren't hosts this version can talk to.
fn describe(service: &ResolvedService) -> Option<DiscoveredHost> {
    let text = |key| service.txt_properties.get_property_val_str(key);
    let device_id = text("id")?;
    // Removal events carry only the instance name, so it has to be the ID.
    if text("proto")? != PROTOCOL_VERSION.to_string() || instance(&service.fullname)? != device_id {
        return None;
    }
    let mut addresses: Vec<IpAddr> = service
        .addresses
        .iter()
        .map(|a| a.to_ip_addr())
        // Useless without the interface they belong to, which an `IpAddr` can't carry.
        .filter(|ip| !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local()))
        .collect();
    // The LAN before the detour over Tailscale, and IPv4 first: hosts listen on it by default.
    addresses.sort_by_key(|ip| (is_tailscale(ip), *ip));
    Some(DiscoveredHost {
        device_id: device_id.into(),
        name: clean_name(text("name").unwrap_or_default()),
        os: clean_name(text("os").unwrap_or_default()),
        addresses,
        port: service.port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iris_proto::auth::DeviceIdentity;

    #[test]
    fn lan_addresses_come_before_tailscale_ones() {
        let properties = [("id", "ID"), ("proto", &PROTOCOL_VERSION.to_string())];
        let ips = "100.64.0.1,fd7a:115c:a1e0::1,192.168.0.2,fd00::2,100.128.0.1";
        let service =
            ServiceInfo::new(SERVICE, "ID", "iris-id.local.", ips, 7890, &properties[..]).unwrap();
        let host = describe(&service.as_resolved_service()).unwrap();
        assert_eq!(
            host.addresses,
            [
                "100.128.0.1",
                "192.168.0.2",
                "fd00::2",
                "100.64.0.1",
                "fd7a:115c:a1e0::1"
            ]
            .map(|ip| ip.parse::<IpAddr>().unwrap())
        );
    }

    #[test]
    fn only_lasting_addresses_are_told_to_clients() {
        let ips = [
            "100.64.0.1",
            "127.0.0.1",
            "192.168.0.2",
            "169.254.7.7",
            "2001:db8::2",
            "fe80::1",
            "::1",
            "fd7a:115c:a1e0::1",
            "10.0.0.2",
            "192.168.0.2",
            "172.16.0.2",
            "100.127.255.254",
        ];
        let kept = lasting(ips.map(|ip| ip.parse().unwrap()).into());
        let expected = [
            "10.0.0.2",
            "172.16.0.2",
            "192.168.0.2",
            "100.64.0.1",
            "100.127.255.254",
        ];
        assert_eq!(kept, expected.map(|ip| ip.parse::<IpAddr>().unwrap()));
    }

    #[test]
    fn a_host_bound_to_one_address_tells_no_other() {
        let told = |bound: &str| reachable_addresses(bound.parse().unwrap());
        assert_eq!(told("192.168.0.2:7900"), ["192.168.0.2:7900"]);
        assert!(told("127.0.0.1:7890").is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a network with multicast"]
    async fn browser_sees_a_host_come_and_go() {
        let id = DeviceIdentity::generate().device_id().to_string();
        let browser = DiscoveryBrowser::start().unwrap();
        let advertiser = HostAdvertiser::start(&id, "Desk", 7890).unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match browser.next().await.unwrap() {
                    DiscoveryEvent::Found(host) if host.device_id == id => {
                        assert_eq!((host.name.as_str(), host.port), ("Desk", 7890));
                        assert_eq!(host.os, std::env::consts::OS);
                        assert!(!host.addresses.is_empty());
                        break;
                    }
                    _ => {}
                }
            }
            tokio::task::spawn_blocking(move || drop(advertiser))
                .await
                .unwrap();
            let lost = DiscoveryEvent::Lost { device_id: id };
            while browser.next().await.unwrap() != lost {}
        })
        .await
        .expect("no announcement");
    }
}
