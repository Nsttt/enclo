//! Which destinations a guest may reach.
//!
//! Three things decide it, checked in this order on every connection and on
//! every address a DNS answer carries:
//!
//! 1. Addresses that are never dialed under any policy or floor: the guest's
//!    own range, `0.0.0.0/8`, multicast, and the reserved block that holds
//!    the broadcast address.
//! 2. The floor, which sits above every policy. Its default is the `host`
//!    entry and the link-local range that holds the cloud metadata address.
//!    `host` is computed at each check from the interfaces the machine has
//!    then, widened to the subnets they are attached to, with loopback
//!    always in it. See [`host_networks`](crate::host::networks).
//! 3. The policy: [`Policy::Public`] refuses everything that is not public
//!    unicast space, [`Policy::Open`] refuses nothing more.
//!
//! Milestone 1 scope: the three built-in policies and a floor of `host` and
//! CIDR entries. There are no rule lists, no domain rules and no pin table.
//! IPv4 only: the stack dials nothing else, so nothing else is classified.

use std::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr;

/// The built-in network policies a sandbox names when it is created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Policy {
    /// No network device at all.
    None,
    /// Public addresses only. The default.
    #[default]
    Public,
    /// Everything the floor allows, private ranges included. It exists only
    /// where the config enables it, and the MCP server never chooses it.
    Open,
}

/// Who asks for a sandbox's policy, for [`Policy::admit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requester {
    /// The MCP server, on behalf of a model.
    Mcp,
    /// Anything else: the CLI or another API client.
    Client,
}

/// Why [`Policy::admit`] refused a policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `open` was asked for and the config does not enable it.
    OpenNotEnabled,
    /// The MCP server asked for `open`, which it may never do.
    OpenFromMcp,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Refusal::OpenNotEnabled => {
                "the network policy `open` is not enabled on this host: it lets a sandbox reach \
                 private networks, and only the host's config file can enable it"
            }
            Refusal::OpenFromMcp => {
                "the MCP server cannot make a sandbox with the network policy `open`. A person \
                 who wants one makes it with the `enclo` command"
            }
        })
    }
}

impl std::error::Error for Refusal {}

/// A name that is not one of the three policies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownPolicy(pub String);

impl fmt::Display for UnknownPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown network policy {:?}: it is one of none, public and open",
            self.0
        )
    }
}

impl std::error::Error for UnknownPolicy {}

impl Policy {
    pub const ALL: [Policy; 3] = [Policy::None, Policy::Public, Policy::Open];

    /// The name the API, the config and the sandbox spec use.
    pub fn as_str(self) -> &'static str {
        match self {
            Policy::None => "none",
            Policy::Public => "public",
            Policy::Open => "open",
        }
    }

    /// What the stack enforces, or `None` when the guest gets no network.
    pub fn egress(self) -> Option<Egress> {
        match self {
            Policy::None => None,
            Policy::Public => Some(Egress::Public),
            Policy::Open => Some(Egress::Open),
        }
    }

    /// The policy a new sandbox gets. `requested` is what the caller asked
    /// for, `None` for the default. `open_enabled` is whether the host's
    /// config enables `open`, which no API call can change.
    ///
    /// `none` and `public` are always admitted, since neither reaches more
    /// than the default does. `open` is refused unless the config enables
    /// it, and always when the MCP server asks: a policy the API client can
    /// widen is a policy a prompt-injected model can widen.
    pub fn admit(
        requested: Option<Policy>,
        open_enabled: bool,
        requester: Requester,
    ) -> Result<Policy, Refusal> {
        match requested.unwrap_or_default() {
            Policy::Open if requester == Requester::Mcp => Err(Refusal::OpenFromMcp),
            Policy::Open if !open_enabled => Err(Refusal::OpenNotEnabled),
            policy => Ok(policy),
        }
    }
}

impl fmt::Display for Policy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Policy {
    type Err = UnknownPolicy;

    fn from_str(name: &str) -> Result<Policy, UnknownPolicy> {
        Policy::ALL
            .into_iter()
            .find(|policy| policy.as_str() == name)
            .ok_or_else(|| UnknownPolicy(name.to_owned()))
    }
}

/// What the stack enforces for a policy that has a network.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Egress {
    /// Public addresses only. The default.
    #[default]
    Public,
    /// Any address the floor allows, private ranges included.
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

/// Ranges no destination is ever in, whatever the policy and the floor:
/// "this network", multicast, and the reserved block with the broadcast
/// address. None of them is somewhere a TCP connection can go.
const NEVER: [(Ipv4Addr, u8); 3] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

/// The range that holds the cloud metadata address, `169.254.169.254`, and
/// the rest of link-local. Part of the default floor.
pub const METADATA_RANGE: (Ipv4Addr, u8) = (Ipv4Addr::new(169, 254, 0, 0), 16);

pub(crate) fn in_network(ip: Ipv4Addr, network: Ipv4Addr, prefix_len: u8) -> bool {
    let mask = u32::MAX
        .checked_shl(32 - u32::from(prefix_len))
        .unwrap_or(0);
    u32::from(ip) & mask == u32::from(network) & mask
}

fn in_any(ip: Ipv4Addr, ranges: &[(Ipv4Addr, u8)]) -> bool {
    ranges
        .iter()
        .any(|&(network, prefix_len)| in_network(ip, network, prefix_len))
}

pub fn is_public(ip: Ipv4Addr) -> bool {
    !in_any(ip, &NOT_PUBLIC)
}

/// The ranges no sandbox reaches whatever its policy says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Floor {
    /// The `host` entry: loopback, every address the machine has, and every
    /// subnet one of them is attached to, computed at each check.
    pub host: bool,
    /// Fixed ranges, as network and prefix length.
    pub ranges: Vec<(Ipv4Addr, u8)>,
}

impl Default for Floor {
    /// The `host` entry and the metadata range.
    fn default() -> Floor {
        Floor {
            host: true,
            ranges: vec![METADATA_RANGE],
        }
    }
}

impl Floor {
    /// A floor that refuses nothing. Only for a host whose operator decided
    /// that, such as a benchmark that serves from the host's own address.
    pub fn empty() -> Floor {
        Floor {
            host: false,
            ranges: Vec::new(),
        }
    }

    /// Reads a floor written as entries: `host`, an address, or an address
    /// with a prefix length such as `10.50.0.0/16`.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Floor, String> {
        let mut floor = Floor::empty();
        for entry in entries {
            let entry = entry.as_ref().trim();
            if entry == "host" {
                floor.host = true;
                continue;
            }
            let (address, prefix_len) = match entry.split_once('/') {
                Some((address, prefix_len)) => (
                    address,
                    prefix_len
                        .parse::<u8>()
                        .ok()
                        .filter(|&n| n <= 32)
                        .ok_or_else(|| format!("bad prefix length in floor entry {entry:?}"))?,
                ),
                None => (entry, 32),
            };
            let address = address.parse::<Ipv4Addr>().map_err(|_| {
                format!("floor entry {entry:?} is not `host` or an IPv4 address or range")
            })?;
            floor.ranges.push((address, prefix_len));
        }
        Ok(floor)
    }
}

/// Why a destination was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denial {
    /// In the guest's own range, or somewhere no connection goes.
    Never,
    /// The floor's `host` entry.
    Host,
    /// One of the floor's fixed ranges.
    Floor,
    /// The policy: not public under `public`.
    Policy,
}

/// Everything that decides whether an address may be reached, for one
/// sandbox.
#[derive(Clone, Debug)]
pub(crate) struct Rules {
    pub egress: Egress,
    pub floor: Floor,
    /// The range the guest's own address lives in. It exists only inside the
    /// stack, so nothing in it is ever dialed: the same numbers on the host's
    /// side would be some other machine.
    pub guest_network: (Ipv4Addr, u8),
}

impl Rules {
    /// Whether `destination` may be reached. `host` gives the networks of the
    /// floor's `host` entry, and is only called when the cheaper checks
    /// pass and the floor has that entry. When it fails, the address is
    /// refused: a floor that cannot be computed does not open up.
    pub fn check(
        &self,
        destination: Ipv4Addr,
        host: impl FnOnce() -> Option<Vec<(Ipv4Addr, u8)>>,
    ) -> Result<(), Denial> {
        if destination.is_broadcast()
            || in_any(destination, &NEVER)
            || in_network(destination, self.guest_network.0, self.guest_network.1)
        {
            return Err(Denial::Never);
        }
        if in_any(destination, &self.floor.ranges) {
            return Err(Denial::Floor);
        }
        if self.egress == Egress::Public && !is_public(destination) {
            return Err(Denial::Policy);
        }
        if self.floor.host {
            if in_network(destination, Ipv4Addr::LOCALHOST, 8) {
                return Err(Denial::Host);
            }
            match host() {
                Some(networks) if !in_any(destination, &networks) => {}
                _ => return Err(Denial::Host),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST_NET: (Ipv4Addr, u8) = (Ipv4Addr::new(10, 60, 0, 0), 24);

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    fn rules(egress: Egress, floor: Floor) -> Rules {
        Rules {
            egress,
            floor,
            guest_network: GUEST_NET,
        }
    }

    /// A laptop on 192.168.1.0/24 that also has a public address on a
    /// directly attached /29, as a rented server would.
    fn laptop() -> Option<Vec<(Ipv4Addr, u8)>> {
        Some(vec![
            (ip("127.0.0.1"), 32),
            (ip("127.0.0.0"), 8),
            (ip("192.168.1.20"), 32),
            (ip("192.168.1.0"), 24),
            (ip("203.0.114.10"), 32),
            (ip("203.0.114.8"), 29),
        ])
    }

    fn no_host() -> Option<Vec<(Ipv4Addr, u8)>> {
        panic!("the host entry was computed for an address an earlier check decides")
    }

    #[test]
    fn public_addresses_are_public() {
        for text in [
            "1.1.1.1",
            "9.9.9.9",
            "93.184.216.34",
            "172.15.255.255",
            "172.32.0.1",
        ] {
            assert!(is_public(ip(text)), "{text}");
        }
    }

    #[test]
    fn everything_else_is_not() {
        for text in [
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
            assert!(!is_public(ip(text)), "{text}");
        }
    }

    #[test]
    fn public_policy_denies_private_loopback_and_metadata() {
        let rules = rules(Egress::Public, Floor::default());
        assert_eq!(rules.check(ip("1.1.1.1"), laptop), Ok(()));
        for text in ["10.50.0.15", "172.16.0.1", "100.64.0.1"] {
            assert_eq!(
                rules.check(ip(text), no_host),
                Err(Denial::Policy),
                "{text}"
            );
        }
        assert_eq!(
            rules.check(ip("169.254.169.254"), no_host),
            Err(Denial::Floor)
        );
        assert_eq!(rules.check(ip("127.0.0.1"), no_host), Err(Denial::Policy));
    }

    #[test]
    fn the_host_entry_refuses_a_public_address_on_the_host_and_its_subnet() {
        let rules = rules(Egress::Public, Floor::default());
        // The host's own public address, and a neighbor on the same segment.
        assert_eq!(rules.check(ip("203.0.114.10"), laptop), Err(Denial::Host));
        assert_eq!(rules.check(ip("203.0.114.9"), laptop), Err(Denial::Host));
        assert_eq!(rules.check(ip("203.0.114.15"), laptop), Err(Denial::Host));
        // Just outside the attached /29 is the internet again.
        assert_eq!(rules.check(ip("203.0.114.16"), laptop), Ok(()));
        assert_eq!(rules.check(ip("203.0.114.7"), laptop), Ok(()));
    }

    #[test]
    fn open_reaches_private_ranges_but_not_the_host_or_its_subnets() {
        let rules = rules(Egress::Open, Floor::default());
        // Private, but not attached: a range a VPN routes.
        assert_eq!(rules.check(ip("10.50.0.15"), laptop), Ok(()));
        assert_eq!(rules.check(ip("100.100.1.1"), laptop), Ok(()));
        // The LAN, the gateway on it, the host and loopback.
        assert_eq!(rules.check(ip("192.168.1.20"), laptop), Err(Denial::Host));
        assert_eq!(rules.check(ip("192.168.1.1"), laptop), Err(Denial::Host));
        assert_eq!(rules.check(ip("192.168.1.77"), laptop), Err(Denial::Host));
        assert_eq!(rules.check(ip("127.0.0.1"), no_host), Err(Denial::Host));
        assert_eq!(rules.check(ip("127.8.0.1"), no_host), Err(Denial::Host));
        assert_eq!(
            rules.check(ip("169.254.169.254"), no_host),
            Err(Denial::Floor)
        );
    }

    #[test]
    fn the_host_entry_follows_the_interfaces_at_each_check() {
        // The laptop moves from one network to another under a running
        // sandbox. The same rules give a different answer.
        let rules = rules(Egress::Open, Floor::default());
        let home = || Some(vec![(ip("192.168.1.0"), 24)]);
        let office = || Some(vec![(ip("10.10.0.0"), 24)]);
        assert_eq!(rules.check(ip("10.10.0.1"), home), Ok(()));
        assert_eq!(rules.check(ip("10.10.0.1"), office), Err(Denial::Host));
        assert_eq!(rules.check(ip("192.168.1.1"), office), Ok(()));
    }

    #[test]
    fn a_host_entry_that_cannot_be_computed_refuses() {
        let rules = rules(Egress::Public, Floor::default());
        assert_eq!(rules.check(ip("1.1.1.1"), || None), Err(Denial::Host));
    }

    #[test]
    fn the_guest_network_and_nowhere_addresses_are_never_reached() {
        let rules = rules(Egress::Open, Floor::empty());
        for text in [
            "10.60.0.1",
            "10.60.0.200",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.251",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert_eq!(rules.check(ip(text), no_host), Err(Denial::Never), "{text}");
        }
    }

    #[test]
    fn an_empty_floor_under_open_reaches_the_host() {
        let rules = rules(Egress::Open, Floor::empty());
        assert_eq!(rules.check(ip("127.0.0.1"), no_host), Ok(()));
        assert_eq!(rules.check(ip("192.168.1.20"), no_host), Ok(()));
        assert_eq!(rules.check(ip("169.254.169.254"), no_host), Ok(()));
    }

    #[test]
    fn a_floor_reads_host_addresses_and_ranges() {
        let floor = Floor::parse(&["host", "10.50.0.0/16", "192.0.2.7"]).unwrap();
        assert!(floor.host);
        assert_eq!(
            floor.ranges,
            vec![(ip("10.50.0.0"), 16), (ip("192.0.2.7"), 32)]
        );
        let rules = rules(Egress::Open, floor);
        assert_eq!(rules.check(ip("10.50.3.4"), no_host), Err(Denial::Floor));
        assert_eq!(rules.check(ip("10.51.3.4"), || Some(vec![])), Ok(()));

        assert!(Floor::parse(&["10.0.0.0/33"]).is_err());
        assert!(Floor::parse(&["hosts"]).is_err());
        assert!(Floor::parse(&["fd00::/8"]).is_err());
        assert_eq!(Floor::parse::<&str>(&[]).unwrap(), Floor::empty());
    }

    #[test]
    fn policies_have_names() {
        for policy in Policy::ALL {
            assert_eq!(policy.as_str().parse::<Policy>(), Ok(policy));
        }
        assert_eq!(Policy::default(), Policy::Public);
        assert!("private".parse::<Policy>().is_err());
        assert_eq!(Policy::None.egress(), None);
        assert_eq!(Policy::Open.egress(), Some(Egress::Open));
    }

    #[test]
    fn open_needs_the_config_and_never_comes_from_mcp() {
        use Requester::{Client, Mcp};
        assert_eq!(Policy::admit(None, false, Mcp), Ok(Policy::Public));
        assert_eq!(
            Policy::admit(Some(Policy::None), false, Mcp),
            Ok(Policy::None)
        );
        assert_eq!(
            Policy::admit(Some(Policy::Open), true, Mcp),
            Err(Refusal::OpenFromMcp)
        );
        assert_eq!(
            Policy::admit(Some(Policy::Open), false, Client),
            Err(Refusal::OpenNotEnabled)
        );
        assert_eq!(
            Policy::admit(Some(Policy::Open), true, Client),
            Ok(Policy::Open)
        );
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
