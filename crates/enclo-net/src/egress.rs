//! Which destinations a guest may reach.
//!
//! Milestone 0 scope: two fixed modes and no rule lists. This is the seed of
//! the policy engine, present from the first commit so the spike never hands
//! a guest the host's loopback or local network by accident.

use std::net::Ipv4Addr;

/// The two built-in modes the design calls `public` and `open`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Egress {
    /// Public addresses only. The default.
    #[default]
    Public,
    /// Any address, including loopback and private ranges on the host's side.
    Open,
}

/// Ranges that are not public unicast address space: private, loopback,
/// link-local (which holds the cloud metadata address), carrier-grade NAT,
/// documentation, benchmarking, multicast, and reserved.
const NOT_PUBLIC: [(Ipv4Addr, u8); 14] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

pub(crate) fn in_network(ip: Ipv4Addr, network: Ipv4Addr, prefix_len: u8) -> bool {
    let mask = u32::MAX
        .checked_shl(32 - u32::from(prefix_len))
        .unwrap_or(0);
    u32::from(ip) & mask == u32::from(network) & mask
}

pub fn is_public(ip: Ipv4Addr) -> bool {
    !NOT_PUBLIC
        .iter()
        .any(|&(network, prefix_len)| in_network(ip, network, prefix_len))
}

impl Egress {
    /// Whether the guest may open a connection to `destination`.
    ///
    /// `guest_network` is the range the guest's own address lives in. It
    /// exists only inside the shim, so nothing in it is ever dialed, in either
    /// mode: the same numbers on the host's side would be some other machine.
    pub fn allows(self, destination: Ipv4Addr, guest_network: (Ipv4Addr, u8)) -> bool {
        if in_network(destination, guest_network.0, guest_network.1) {
            return false;
        }
        match self {
            Egress::Public => is_public(destination),
            Egress::Open => !destination.is_unspecified() && !destination.is_broadcast(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST_NET: (Ipv4Addr, u8) = (Ipv4Addr::new(10, 60, 0, 0), 24);

    #[test]
    fn public_addresses_are_public() {
        for ip in [
            "1.1.1.1",
            "9.9.9.9",
            "93.184.216.34",
            "172.15.255.255",
            "172.32.0.1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn everything_else_is_not() {
        for ip in [
            "0.0.0.0",
            "10.50.0.15",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.251",
            "255.255.255.255",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn public_mode_denies_private_and_loopback() {
        let egress = Egress::Public;
        assert!(egress.allows("1.1.1.1".parse().unwrap(), GUEST_NET));
        assert!(!egress.allows("127.0.0.1".parse().unwrap(), GUEST_NET));
        assert!(!egress.allows("10.50.0.15".parse().unwrap(), GUEST_NET));
        assert!(!egress.allows("169.254.169.254".parse().unwrap(), GUEST_NET));
    }

    #[test]
    fn open_mode_allows_private_but_never_the_guest_network() {
        let egress = Egress::Open;
        assert!(egress.allows("127.0.0.1".parse().unwrap(), GUEST_NET));
        assert!(egress.allows("10.50.0.15".parse().unwrap(), GUEST_NET));
        assert!(!egress.allows("10.60.0.1".parse().unwrap(), GUEST_NET));
        assert!(!egress.allows("10.60.0.200".parse().unwrap(), GUEST_NET));
        assert!(!egress.allows("0.0.0.0".parse().unwrap(), GUEST_NET));
        assert!(!egress.allows("255.255.255.255".parse().unwrap(), GUEST_NET));
    }

    #[test]
    fn prefix_edges() {
        let any = Ipv4Addr::new(0, 0, 0, 0);
        assert!(in_network(Ipv4Addr::new(8, 8, 8, 8), any, 0));
        let host = Ipv4Addr::new(10, 50, 0, 15);
        assert!(in_network(host, host, 32));
        assert!(!in_network(Ipv4Addr::new(10, 50, 0, 16), host, 32));
    }
}
