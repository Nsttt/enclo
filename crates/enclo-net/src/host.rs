//! The floor's `host` entry: what the machine's own interfaces say it is.
//!
//! Read from `getifaddrs(3)` each time it is needed, because a laptop changes
//! networks under a running sandbox and a list made at boot would describe a
//! network it has left. Every IPv4 address on every interface is in it, up or
//! down, with the subnet the interface's netmask attaches it to, and the
//! peer of a point-to-point link. Loopback is always in it, whatever the
//! interfaces say.
//!
//! Left out: IPv6, since the stack dials IPv4 only, and anything reached
//! through the default gateway, such as a range a VPN routes without an
//! interface address in it.

use std::io;
use std::net::Ipv4Addr;
use std::ptr;

/// The networks of the `host` entry, as network and prefix length.
pub fn networks() -> io::Result<Vec<(Ipv4Addr, u8)>> {
    let mut networks = vec![(Ipv4Addr::new(127, 0, 0, 0), 8)];
    let mut list: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `list` is a valid place for the result, freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut entry = list;
    while !entry.is_null() {
        // SAFETY: `entry` is a node of the list getifaddrs returned, which
        // stays valid until freeifaddrs.
        let ifa = unsafe { &*entry };
        entry = ifa.ifa_next;
        let Some(address) = ipv4_of(ifa.ifa_addr) else {
            continue;
        };
        networks.push((address, 32));
        if let Some(mask) = ipv4_of(ifa.ifa_netmask) {
            let prefix_len = u32::from(mask).leading_ones() as u8;
            // A zero netmask attaches nothing. It is a quirk of some tunnel
            // drivers, not a claim that the whole internet is on-link.
            if prefix_len > 0 {
                networks.push((address, prefix_len));
            }
        }
        if ifa.ifa_flags & libc::IFF_POINTOPOINT as libc::c_uint != 0
            && let Some(peer) = ipv4_of(peer_of(ifa))
        {
            networks.push((peer, 32));
        }
    }
    // SAFETY: `list` came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(list) };
    Ok(networks)
}

#[cfg(target_os = "linux")]
fn peer_of(ifa: &libc::ifaddrs) -> *const libc::sockaddr {
    ifa.ifa_ifu
}

#[cfg(not(target_os = "linux"))]
fn peer_of(ifa: &libc::ifaddrs) -> *const libc::sockaddr {
    ifa.ifa_dstaddr
}

fn ipv4_of(address: *const libc::sockaddr) -> Option<Ipv4Addr> {
    if address.is_null() {
        return None;
    }
    // SAFETY: a non-null address from getifaddrs points at a sockaddr whose
    // family says how large it is, and AF_INET means a sockaddr_in.
    unsafe {
        if i32::from((*address).sa_family) != libc::AF_INET {
            return None;
        }
        let address = &*(address as *const libc::sockaddr_in);
        Some(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::egress::in_network;

    #[test]
    fn loopback_and_this_hosts_outbound_address_are_in_it() {
        let networks = networks().unwrap();
        let covered = |ip: Ipv4Addr| networks.iter().any(|&(n, p)| in_network(ip, n, p));
        assert!(covered(Ipv4Addr::LOCALHOST));
        assert!(covered(Ipv4Addr::new(127, 1, 2, 3)));
        // The address this host would send from. Connecting a UDP socket
        // sends nothing. A host with no route has no such address.
        let probe = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        if probe.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).is_ok()
            && let Ok(std::net::SocketAddr::V4(local)) = probe.local_addr()
        {
            assert!(covered(*local.ip()), "{local} missing from {networks:?}");
        }
    }
}
