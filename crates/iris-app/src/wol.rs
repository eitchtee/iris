//! Wakes hosts with Wake-on-LAN.

use std::{
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
};

use crate::state::SavedDevice;

const PORT: u16 = 9;

/// Takes `AA:BB:CC:DD:EE:FF` and `AA-BB-CC-DD-EE-FF`.
pub fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let separator = if text.contains('-') { '-' } else { ':' };
    let mut mac = [0; 6];
    let mut parts = text.split(separator);
    for byte in &mut mac {
        let part = parts.next()?;
        // `from_str_radix` alone would take a sign.
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xFF; 102];
    for copy in packet[6..].as_chunks_mut().0 {
        *copy = mac;
    }
    packet
}

/// The broadcast address of the LAN that a `host:port` is in.
//
// shortcut: takes every LAN for a /24, have hosts tell their prefix when others matter.
fn subnet_broadcast(address: &str) -> Option<Ipv4Addr> {
    let ip = *address.parse::<SocketAddrV4>().ok()?.ip();
    let [a, b, c, _] = ip.octets();
    ip.is_private().then_some(Ipv4Addr::new(a, b, c, 255))
}

/// Blocks. Succeeds if any packet got out, because nothing tells whether one arrived.
pub fn wake(device: &SavedDevice) -> io::Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    let mut targets = vec![Ipv4Addr::BROADCAST];
    targets.extend(device.addresses().filter_map(|a| subnet_broadcast(a)));
    targets.sort();
    targets.dedup();
    let mut result = Err(io::Error::new(ErrorKind::InvalidData, "no MAC address"));
    for mac in device.mac_addresses.iter().filter_map(|mac| parse_mac(mac)) {
        for target in &targets {
            let sent = socket.send_to(&magic_packet(mac), (*target, PORT));
            if result.is_err() {
                result = sent.map(drop);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x0F];

    #[test]
    fn a_magic_packet_repeats_the_address_after_six_ff() {
        let packet = magic_packet(MAC);
        assert_eq!(packet.len(), 102);
        assert_eq!(packet[..6], [0xFF; 6]);
        assert_eq!(packet[6..], MAC.repeat(16));
    }

    #[test]
    fn only_whole_mac_addresses_are_read() {
        for text in ["AA:BB:CC:DD:EE:0F", "aa-bb-cc-dd-ee-0f"] {
            assert_eq!(parse_mac(text), Some(MAC), "{text}");
        }
        for text in [
            "",
            "AA:BB:CC:DD:EE",
            "AA:BB:CC:DD:EE:0F:00",
            "AA:BB:CC:DD:EE:F",
            "AA:BB:CC:DD:EE:+F",
            "AA:BB:CC:DD:EE:GG",
            "AA:BB:CC-DD-EE-0F",
            "AABBCCDDEE0F",
        ] {
            assert_eq!(parse_mac(text), None, "{text}");
        }
    }

    #[test]
    fn only_lan_addresses_have_a_subnet_to_broadcast_to() {
        let broadcast = |address| subnet_broadcast(address).map(|ip| ip.to_string());
        for (address, expected) in [
            ("192.168.1.50:7890", "192.168.1.255"),
            ("10.1.2.3:7890", "10.1.2.255"),
            ("172.31.0.9:7890", "172.31.0.255"),
        ] {
            assert_eq!(broadcast(address).as_deref(), Some(expected));
        }
        // The internet, Tailscale, this machine, IPv6 and a name.
        for address in [
            "8.8.8.8:7890",
            "100.64.0.2:7890",
            "127.0.0.1:7890",
            "[fd00::2]:7890",
            "desk:7890",
        ] {
            assert_eq!(broadcast(address), None, "{address}");
        }
    }
}
