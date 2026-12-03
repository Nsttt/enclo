//! What the DNS gateway knows about DNS: enough of the message format to
//! find the addresses an answer carries, the system's resolvers for the
//! fallback, and a probe that says which resolver a sandbox would use.
//!
//! The gateway forwards queries as they are and reads answers only to judge
//! them. An answer with an A record in a range the floor or the policy
//! denies is replaced by `NXDOMAIN` for the guest's question, which stops
//! DNS rebinding. One bad record refuses the whole answer, since a guest
//! that gets the good records would still try them in an order of its own.
//!
//! Left out: AAAA records are passed on unjudged, because the guest has no
//! IPv6 and the stack dials none. Domain rules, the pin table and DNS over
//! TCP are not here.

use std::collections::hash_map::RandomState;
use std::fmt;
#[cfg(unix)]
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

/// The public resolvers a sandbox uses unless its spec names others.
pub const DEFAULT_UPSTREAMS: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)];

pub const PORT: u16 = 53;

const HEADER_LEN: usize = 12;
const TYPE_A: u16 = 1;
const CLASS_IN: u16 = 1;
const FLAG_QR: u16 = 0x8000;
const FLAG_RD: u16 = 0x0100;
const FLAG_RA: u16 = 0x0080;
const OPCODE_MASK: u16 = 0x7800;
const RCODE_NXDOMAIN: u16 = 3;

/// The message's ID, or `None` if it is too short to be DNS.
pub(crate) fn id_of(message: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(*message.first_chunk::<2>()?))
}

/// Skips the name at `at` and returns the offset after it. A compression
/// pointer ends a name, so this never follows one.
fn skip_name(message: &[u8], mut at: usize) -> Option<usize> {
    // A name has at most 127 labels. Stop a malformed one well before the
    // end of a buffer would.
    for _ in 0..128 {
        let len = *message.get(at)? as usize;
        match len & 0xc0 {
            0x00 if len == 0 => return Some(at + 1),
            0x00 => at += 1 + len,
            0xc0 => {
                message.get(at + 1)?;
                return Some(at + 2);
            }
            _ => return None,
        }
    }
    None
}

fn u16_at(message: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        message.get(at..at + 2)?.try_into().ok()?,
    ))
}

/// The offset just after the question section, checking it has the one
/// question every query the gateway forwards has.
fn question_end(message: &[u8]) -> Option<usize> {
    if message.len() < HEADER_LEN || u16_at(message, 4)? != 1 {
        return None;
    }
    let end = skip_name(message, HEADER_LEN)? + 4;
    (end <= message.len()).then_some(end)
}

/// Every IPv4 address in the A records of an answer, from all three of its
/// record sections. `None` when the message does not parse, which the
/// gateway treats as an answer it cannot judge.
pub(crate) fn a_records(message: &[u8]) -> Option<Vec<Ipv4Addr>> {
    if message.len() < HEADER_LEN {
        return None;
    }
    let questions = u16_at(message, 4)?;
    let records =
        u16_at(message, 6)? as usize + u16_at(message, 8)? as usize + u16_at(message, 10)? as usize;
    let mut at = HEADER_LEN;
    for _ in 0..questions {
        at = skip_name(message, at)? + 4;
    }
    let mut addresses = Vec::new();
    for _ in 0..records {
        at = skip_name(message, at)?;
        let kind = u16_at(message, at)?;
        let class = u16_at(message, at + 2)?;
        let len = u16_at(message, at + 8)? as usize;
        let data = message.get(at + 10..at + 10 + len)?;
        if kind == TYPE_A && class == CLASS_IN {
            let octets: [u8; 4] = data.try_into().ok()?;
            addresses.push(Ipv4Addr::from(octets));
        }
        at += 10 + len;
    }
    (at <= message.len()).then_some(addresses)
}

/// `NXDOMAIN` for the question in `query`, with no records. What the guest
/// gets in place of an answer that points somewhere it may not go. `None`
/// when the query has no question to repeat.
pub(crate) fn nxdomain(query: &[u8]) -> Option<Vec<u8>> {
    let end = question_end(query)?;
    let flags = u16_at(query, 2)?;
    let flags = FLAG_QR | (flags & (OPCODE_MASK | FLAG_RD)) | FLAG_RA | RCODE_NXDOMAIN;
    let mut answer = Vec::with_capacity(end);
    answer.extend_from_slice(&query[..2]);
    answer.extend_from_slice(&flags.to_be_bytes());
    answer.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    answer.extend_from_slice(&query[HEADER_LEN..end]);
    Some(answer)
}

/// The IPv4 nameservers in the system's resolver configuration, in order.
/// On macOS `/etc/resolv.conf` is written by the system from the resolvers
/// of the primary network, and changes when the network does. On Linux it
/// may name a local stub such as systemd-resolved's `127.0.0.53`, which the
/// supervisor reaches like any other: it is the supervisor's query, not the
/// guest's connection.
///
/// Windows keeps no such file: there they are the IPv4 resolvers of every
/// adapter that is up, in the order Windows lists the adapters, without
/// repeats.
#[cfg(windows)]
pub fn system_resolvers() -> Vec<Ipv4Addr> {
    let mut resolvers: Vec<Ipv4Addr> = Vec::new();
    for adapter in crate::host::windows::adapters().unwrap_or_default() {
        if adapter.up {
            for ip in adapter.dns {
                if !ip.is_unspecified() && !resolvers.contains(&ip) {
                    resolvers.push(ip);
                }
            }
        }
    }
    resolvers
}

/// The IPv4 nameservers in the system's resolver configuration, in order.
#[cfg(unix)]
pub fn system_resolvers() -> Vec<Ipv4Addr> {
    fs::read_to_string("/etc/resolv.conf")
        .map(|text| parse_resolv_conf(&text))
        .unwrap_or_default()
}

#[cfg_attr(windows, allow(dead_code))]
fn parse_resolv_conf(text: &str) -> Vec<Ipv4Addr> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == "nameserver")
                .then(|| words.next()?.parse::<Ipv4Addr>().ok())
                .flatten()
        })
        .filter(|ip| !ip.is_unspecified())
        .collect()
}

/// The resolver a sandbox's DNS would go to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolver {
    /// One of the configured public upstreams answered.
    Upstream(Ipv4Addr),
    /// None of them did, and these system resolvers are the fallback. The
    /// first of them answered.
    System(Vec<Ipv4Addr>),
    /// Nothing answered: the upstreams are unreachable, and the system has
    /// no resolver that answers either.
    Nothing,
}

impl fmt::Display for Resolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |ips: &[Ipv4Addr]| {
            ips.iter()
                .map(Ipv4Addr::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self {
            Resolver::Upstream(ip) => write!(f, "sandboxes resolve names through {ip}"),
            Resolver::System(ips) => write!(
                f,
                "the public resolvers do not answer on this network, so sandboxes resolve names \
                 through the system's: {}. Answers that point into a private range are still \
                 dropped",
                list(ips)
            ),
            Resolver::Nothing => write!(
                f,
                "no resolver answers, neither the public ones nor the system's, so sandboxes \
                 cannot look up names on this network"
            ),
        }
    }
}

/// A query for the root's name servers: small, answered by every resolver
/// from its cache, and about no name of the user's.
fn root_query(id: u16) -> Vec<u8> {
    let mut query = Vec::with_capacity(17);
    query.extend_from_slice(&id.to_be_bytes());
    query.extend_from_slice(&FLAG_RD.to_be_bytes());
    query.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    // The root name, type NS, class IN.
    query.extend_from_slice(&[0, 0, 2, 0, 1]);
    query
}

/// Whether `server` answers a query within `timeout`.
fn answers(server: SocketAddrV4, timeout: Duration) -> bool {
    let attempt = || -> io::Result<bool> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.connect(server)?;
        let id = RandomState::new().build_hasher().finish() as u16;
        socket.send(&root_query(id))?;
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 1500];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            socket.set_read_timeout(Some(left))?;
            let len = socket.recv(&mut buf)?;
            if id_of(&buf[..len]) == Some(id) && len >= HEADER_LEN {
                return Ok(true);
            }
        }
    };
    attempt().unwrap_or(false)
}

/// Which resolver a sandbox would use now, given its configured upstreams:
/// the same order the gateway tries, the upstreams first and then the
/// system's. Each server gets `timeout`. For `enclo doctor`.
pub fn resolver_in_use(upstreams: &[Ipv4Addr], timeout: Duration) -> Resolver {
    for &ip in upstreams {
        if answers(SocketAddrV4::new(ip, PORT), timeout) {
            return Resolver::Upstream(ip);
        }
    }
    let system = system_resolvers();
    match system
        .iter()
        .position(|&ip| answers(SocketAddrV4::new(ip, PORT), timeout))
    {
        Some(first) => Resolver::System(system[first..].to_vec()),
        None => Resolver::Nothing,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A query for `name`, type A, with the ID given.
    pub(crate) fn query(id: u16, name: &str) -> Vec<u8> {
        let mut message = id.to_be_bytes().to_vec();
        message.extend_from_slice(&FLAG_RD.to_be_bytes());
        message.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        for label in name.split('.') {
            message.push(label.len() as u8);
            message.extend_from_slice(label.as_bytes());
        }
        message.extend_from_slice(&[0, 0, 1, 0, 1]);
        message
    }

    /// The answer to `query` with one A record per address, each naming the
    /// question by a compression pointer, as resolvers write them.
    pub(crate) fn answer(query: &[u8], addresses: &[Ipv4Addr]) -> Vec<u8> {
        let mut message = query.to_vec();
        message[2] |= 0x80;
        message[3] |= 0x80;
        message[6..8].copy_from_slice(&(addresses.len() as u16).to_be_bytes());
        for ip in addresses {
            message.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
            message.extend_from_slice(&ip.octets());
        }
        message
    }

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    #[test]
    fn the_addresses_of_an_answer_are_found() {
        let q = query(7, "example.org");
        let a = answer(&q, &[ip("93.184.216.34"), ip("127.0.0.1")]);
        assert_eq!(
            a_records(&a),
            Some(vec![ip("93.184.216.34"), ip("127.0.0.1")])
        );
        assert_eq!(a_records(&q), Some(vec![]));
    }

    #[test]
    fn a_cname_before_the_address_is_skipped_over() {
        let q = query(9, "www.example.org");
        let mut a = answer(&q, &[]);
        a[7] = 2;
        // www.example.org CNAME example.org, written as a pointer into the
        // question's name.
        a.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xc0, 16]);
        a.extend_from_slice(&[0xc0, 16, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 10, 0, 0, 7]);
        assert_eq!(a_records(&a), Some(vec![ip("10.0.0.7")]));
    }

    #[test]
    fn records_in_the_additional_section_count_too() {
        let q = query(9, "example.org");
        let mut a = answer(&q, &[ip("1.2.3.4")]);
        a[11] = 1;
        a.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 168, 0, 1]);
        assert_eq!(a_records(&a), Some(vec![ip("1.2.3.4"), ip("192.168.0.1")]));
    }

    #[test]
    fn a_message_that_does_not_parse_is_not_judged_safe() {
        let q = query(1, "example.org");
        let a = answer(&q, &[ip("1.2.3.4")]);
        // Cut off in the middle of the record's data.
        assert_eq!(a_records(&a[..a.len() - 2]), None);
        assert_eq!(a_records(&a[..5]), None);
        // A record count that claims more than is there.
        let mut more = a.clone();
        more[7] = 2;
        assert_eq!(a_records(&more), None);
        // A label length with the reserved bits set.
        let mut bad = a.clone();
        bad[12] = 0x80;
        assert_eq!(a_records(&bad), None);
        // An A record whose data is not four bytes long.
        let mut short = q.clone();
        short[7] = 1;
        short.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 3, 1, 2, 3]);
        assert_eq!(a_records(&short), None);
    }

    #[test]
    fn nxdomain_repeats_the_question_and_nothing_else() {
        let mut q = query(0xbeef, "rebind.example");
        // An EDNS record in the query is not carried over.
        q[11] = 1;
        q.extend_from_slice(&[0, 0, 41, 4, 0xd0, 0, 0, 0, 0, 0, 0]);
        let refused = nxdomain(&q).unwrap();
        assert_eq!(&refused[..2], &[0xbe, 0xef]);
        assert_eq!(refused[2] & 0x80, 0x80, "not marked as a response");
        assert_eq!(refused[3] & 0x0f, 3, "not NXDOMAIN");
        assert_eq!(&refused[4..12], &[0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&refused[12..], &q[12..q.len() - 11]);
        assert_eq!(a_records(&refused), Some(vec![]));
        assert_eq!(nxdomain(&q[..8]), None);
    }

    #[test]
    fn resolv_conf_gives_its_ipv4_nameservers_in_order() {
        let text = "# generated\nsearch example.lan\nnameserver 10.20.0.3\n\
                    nameserver fe80::1%en0\nnameserver   8.8.8.8  \nnameserver 0.0.0.0\n\
                    options ndots:1\n";
        assert_eq!(
            parse_resolv_conf(text),
            vec![ip("10.20.0.3"), ip("8.8.8.8")]
        );
        assert!(parse_resolv_conf("").is_empty());
    }

    #[test]
    fn the_probe_names_the_first_server_that_answers() {
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let std::net::SocketAddr::V4(addr) = server.local_addr().unwrap() else {
            unreachable!()
        };
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            if let Ok((len, from)) = server.recv_from(&mut buf) {
                let mut reply = buf[..len].to_vec();
                reply[2] |= 0x80;
                server.send_to(&reply, from).unwrap();
            }
        });
        assert!(answers(addr, Duration::from_secs(2)));
        // A port nothing listens on.
        let dead = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let std::net::SocketAddr::V4(dead) = dead.local_addr().unwrap() else {
            unreachable!()
        };
        assert!(!answers(dead, Duration::from_millis(200)));
    }
}
