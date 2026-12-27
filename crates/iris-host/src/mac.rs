//! The hardware addresses that wake this machine over Wake-on-LAN.

use std::net::SocketAddr;

/// Those of the network adapters, as `AA:BB:CC:DD:EE:FF`. None if clients can only be on this
/// machine.
pub(crate) fn addresses(bound: SocketAddr) -> Vec<String> {
    if bound.ip().is_loopback() {
        return Vec::new();
    }
    format(adapters())
}

fn format(mut macs: Vec<[u8; 6]>) -> Vec<String> {
    macs.retain(|mac| *mac != [0; 6]);
    macs.sort();
    macs.dedup();
    macs.iter()
        .map(|mac| mac.map(|byte| format!("{byte:02X}")).join(":"))
        .collect()
}

#[cfg(windows)]
fn adapters() -> Vec<[u8; 6]> {
    use windows::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS, WIN32_ERROR},
        NetworkManagement::IpHelper::{
            GetAdaptersAddresses, GetIfEntry2, GAA_FLAG_INCLUDE_ALL_INTERFACES,
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GAA_FLAG_SKIP_UNICAST, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2,
        },
        Networking::WinSock::AF_UNSPEC,
    };

    // An adapter that a Hyper-V switch has taken over shows only among all interfaces.
    let flags = GAA_FLAG_INCLUDE_ALL_INTERFACES
        | GAA_FLAG_SKIP_UNICAST
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 32 * 1024;
    // Of `u64`s, for the alignment of the entries.
    let mut buffer: Vec<u64> = Vec::new();
    let mut result = ERROR_BUFFER_OVERFLOW;
    // Adapters can appear between the calls.
    for _ in 0..4 {
        buffer.resize((size as usize).div_ceil(8), 0);
        let list = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `buffer` has room for `size` bytes.
        result = WIN32_ERROR(unsafe {
            GetAdaptersAddresses(AF_UNSPEC.0.into(), flags, None, Some(list), &mut size)
        });
        if result != ERROR_BUFFER_OVERFLOW {
            break;
        }
    }
    if result != ERROR_SUCCESS {
        log::warn!(
            "cannot list this device's network adapters: {}",
            result.to_hresult()
        );
        return Vec::new();
    }
    let mut macs = Vec::new();
    let mut next = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: the call succeeded, so the list in `buffer` is valid and ends with null.
    while let Some(adapter) = unsafe { next.as_ref() } {
        next = adapter.Next;
        if adapter.PhysicalAddressLength != 6 {
            continue;
        }
        let mut row = MIB_IF_ROW2 {
            InterfaceLuid: adapter.Luid,
            ..Default::default()
        };
        // SAFETY: `row` names the interface and is writable.
        let known = unsafe { GetIfEntry2(&mut row) } == ERROR_SUCCESS;
        // The first bit is `HardwareInterface`, which virtual adapters lack.
        if known && row.InterfaceAndOperStatusFlags._bitfield & 1 != 0 {
            let [a, b, c, d, e, f, ..] = adapter.PhysicalAddress;
            macs.push([a, b, c, d, e, f]);
        }
    }
    macs
}

#[cfg(target_os = "macos")]
fn adapters() -> Vec<[u8; 6]> {
    use std::ffi::CStr;

    let mut list = std::ptr::null_mut();
    // SAFETY: `list` is writable, and freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        let error = std::io::Error::last_os_error();
        log::warn!("cannot list this device's network adapters: {error}");
        return Vec::new();
    }
    let mut macs = Vec::new();
    let mut next = list.cast_const();
    // SAFETY: the call succeeded, so the list is valid and ends with null.
    while let Some(interface) = unsafe { next.as_ref() } {
        next = interface.ifa_next;
        // SAFETY: the address is null or valid.
        let family = unsafe { interface.ifa_addr.as_ref() }.map(|address| address.sa_family);
        // SAFETY: the name is a C string.
        let name = unsafe { CStr::from_ptr(interface.ifa_name) };
        // Ethernet and Wi-Fi. Bridges, tunnels and AirDrop have other names.
        if family.map(i32::from) != Some(libc::AF_LINK) || !name.to_bytes().starts_with(b"en") {
            continue;
        }
        // SAFETY: addresses of this family are a `sockaddr_dl`.
        let link = unsafe {
            interface
                .ifa_addr
                .cast::<libc::sockaddr_dl>()
                .read_unaligned()
        };
        // The name comes before the address.
        let start = usize::from(link.sdl_nlen);
        let mac = link.sdl_data.get(start..start + 6);
        if let Some(&[a, b, c, d, e, f]) = mac.filter(|_| link.sdl_alen == 6) {
            macs.push([a, b, c, d, e, f].map(|byte| byte as u8));
        }
    }
    // SAFETY: it is from `getifaddrs`, and nothing points into it any more.
    unsafe { libc::freeifaddrs(list) };
    macs
}

#[cfg(not(any(windows, target_os = "macos")))]
fn adapters() -> Vec<[u8; 6]> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_addresses_are_told_once_and_without_empty_ones() {
        let (one, two) = ([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x0F], [2, 0, 0, 0, 0, 1]);
        assert_eq!(
            format(vec![one, [0; 6], two, one]),
            ["02:00:00:00:00:01", "AA:BB:CC:DD:EE:0F"]
        );
    }

    #[test]
    fn a_host_only_for_this_machine_tells_no_mac_address() {
        assert!(addresses("127.0.0.1:7890".parse().unwrap()).is_empty());
    }

    #[test]
    #[ignore = "needs a network adapter"]
    fn this_machine_has_a_mac_address() {
        let macs = addresses("0.0.0.0:7890".parse().unwrap());
        println!("{macs:?}");
        assert!(!macs.is_empty());
    }
}
