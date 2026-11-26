//! The stack that terminates all guest traffic.
//!
//! One thread owns a smoltcp interface that plays gateway for the guest. It
//! accepts every TCP connection the guest opens, whatever the destination
//! address, and for each one dials the real destination with an ordinary
//! socket and copies bytes both ways. DNS queries to the gateway are forwarded
//! to the configured resolvers. Nothing the guest sends reaches a host
//! interface as a packet.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, HardwareAddress, IpAddress, IpCidr,
    IpEndpoint, IpListenEndpoint, IpProtocol, Ipv4Packet, TcpPacket,
};
use socket2::{Domain, Protocol, Socket, Type};

use crate::egress::Egress;
use crate::link::VmLink;

/// Per direction, per connection. Large enough that the receive window never
/// limits a transfer, small enough that a full table stays reasonable.
const TCP_BUFFER: usize = 256 * 1024;
const MAX_CONNECTIONS: usize = 256;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

const DNS_PORT: u16 = 53;
const DNS_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_DNS_QUERIES: usize = 64;
const MAX_DNS_MESSAGE: usize = 4096;

/// How long the loop sleeps when nothing is scheduled.
const IDLE_POLL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug)]
pub struct StackConfig {
    /// The stack's own address: the guest's gateway and resolver.
    pub gateway: Ipv4Addr,
    /// Prefix length of the guest network that `gateway` sits in.
    pub prefix_len: u8,
    /// The hardware address the guest sees for every destination.
    pub gateway_mac: [u8; 6],
    /// Resolvers that guest DNS queries are forwarded to, tried in order.
    pub dns_upstream: Vec<SocketAddrV4>,
    pub egress: Egress,
}

/// Counters, updated by the stack thread and readable from any other.
#[derive(Debug, Default)]
pub struct Stats {
    frames_from_guest: AtomicU64,
    frames_to_guest: AtomicU64,
    bytes_from_guest: AtomicU64,
    bytes_to_guest: AtomicU64,
    tcp_accepted: AtomicU64,
    tcp_denied: AtomicU64,
    tcp_dial_failed: AtomicU64,
    tcp_bytes_up: AtomicU64,
    tcp_bytes_down: AtomicU64,
    dns_queries: AtomicU64,
    dns_answers: AtomicU64,
    dns_dropped: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatsSnapshot {
    /// Ethernet frames and bytes on the guest's link.
    pub frames_from_guest: u64,
    pub frames_to_guest: u64,
    pub bytes_from_guest: u64,
    pub bytes_to_guest: u64,
    /// Connections the guest opened that were dialed out.
    pub tcp_accepted: u64,
    /// Connection attempts refused by the egress mode or the connection cap.
    pub tcp_denied: u64,
    /// Connections accepted from the guest whose real destination failed.
    pub tcp_dial_failed: u64,
    /// Payload bytes relayed guest to destination, and back.
    pub tcp_bytes_up: u64,
    pub tcp_bytes_down: u64,
    pub dns_queries: u64,
    pub dns_answers: u64,
    /// Queries sent to an address other than the gateway, or over the cap.
    pub dns_dropped: u64,
}

impl Stats {
    pub fn snapshot(&self) -> StatsSnapshot {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        StatsSnapshot {
            frames_from_guest: get(&self.frames_from_guest),
            frames_to_guest: get(&self.frames_to_guest),
            bytes_from_guest: get(&self.bytes_from_guest),
            bytes_to_guest: get(&self.bytes_to_guest),
            tcp_accepted: get(&self.tcp_accepted),
            tcp_denied: get(&self.tcp_denied),
            tcp_dial_failed: get(&self.tcp_dial_failed),
            tcp_bytes_up: get(&self.tcp_bytes_up),
            tcp_bytes_down: get(&self.tcp_bytes_down),
            dns_queries: get(&self.dns_queries),
            dns_answers: get(&self.dns_answers),
            dns_dropped: get(&self.dns_dropped),
        }
    }
}

fn bump(counter: &AtomicU64, by: u64) {
    counter.fetch_add(by, Ordering::Relaxed);
}

/// A running stack.
pub struct Handle {
    stats: Arc<Stats>,
    thread: JoinHandle<io::Result<()>>,
}

impl Handle {
    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    /// Waits for the stack to stop, which it does when the guest's end of the
    /// link closes.
    pub fn join(self) -> io::Result<()> {
        self.thread
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("network stack panicked")))
    }
}

/// Creates the socket pair for a guest's network device. The first end goes
/// to the VMM, the second to [`spawn`].
pub fn vm_socket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let (vmm, stack) = Socket::pair(Domain::UNIX, Type::STREAM, None)?;
    // The default Unix socket buffer is a few kilobytes on macOS, which makes
    // every frame a context switch. Take the largest size the host allows.
    for socket in [&vmm, &stack] {
        for size in [4 << 20, 2 << 20, 1 << 20, 512 << 10, 256 << 10] {
            if socket.set_send_buffer_size(size).is_ok()
                && socket.set_recv_buffer_size(size).is_ok()
            {
                break;
            }
        }
    }
    Ok((vmm.into(), stack.into()))
}

/// Starts the stack on its own thread. `vm_socket` is the stack's end of the
/// pair from [`vm_socket_pair`].
pub fn spawn(config: StackConfig, vm_socket: OwnedFd) -> io::Result<Handle> {
    let stats = Arc::new(Stats::default());
    let mut stack = Stack::new(config, UnixStream::from(vm_socket), stats.clone())?;
    let thread = thread::Builder::new()
        .name("enclo-net".to_owned())
        .spawn(move || stack.run())?;
    Ok(Handle { stats, thread })
}

/// The host side of one guest connection.
enum Host {
    /// The guest's handshake with the stack is still in flight.
    Pending,
    /// The real destination is being dialed.
    Connecting {
        stream: TcpStream,
        since: Instant,
        /// poll(2) reported the socket writable or failed.
        ready: bool,
    },
    Connected {
        stream: TcpStream,
        /// The last read or write did not block, so try again without
        /// waiting for poll(2).
        readable: bool,
        writable: bool,
        /// The destination closed its sending side.
        eof: bool,
        /// The guest closed its sending side and that was passed on.
        shut: bool,
    },
    /// Nothing left to relay. The smoltcp socket is finishing on its own.
    Done,
}

struct Conn {
    handle: SocketHandle,
    /// The guest endpoint whose SYN created this connection.
    source: SocketAddrV4,
    destination: SocketAddrV4,
    created: Instant,
    host: Host,
}

struct DnsQuery {
    socket: UdpSocket,
    guest: IpEndpoint,
    payload: Vec<u8>,
    /// Index into `dns_upstream` of the resolver currently being asked.
    upstream: usize,
    deadline: Instant,
    readable: bool,
}

enum Token {
    Vm,
    Conn(usize),
    Dns(usize),
}

pub(crate) struct Stack {
    config: StackConfig,
    guest_network: (Ipv4Addr, u8),
    link: VmLink,
    iface: Interface,
    sockets: SocketSet<'static>,
    dns: SocketHandle,
    conns: Vec<Conn>,
    queries: Vec<DnsQuery>,
    stats: Arc<Stats>,
    epoch: Instant,
}

/// If `frame` is the first packet of a TCP connection, its two endpoints.
fn tcp_syn(frame: &[u8]) -> Option<(SocketAddrV4, SocketAddrV4)> {
    let ethernet = EthernetFrame::new_checked(frame).ok()?;
    if ethernet.ethertype() != EthernetProtocol::Ipv4 {
        return None;
    }
    let ip = Ipv4Packet::new_checked(ethernet.payload()).ok()?;
    if ip.next_header() != IpProtocol::Tcp || ip.more_frags() || ip.frag_offset() != 0 {
        return None;
    }
    let tcp = TcpPacket::new_checked(ip.payload()).ok()?;
    if !tcp.syn() || tcp.ack() {
        return None;
    }
    Some((
        SocketAddrV4::new(ip.src_addr(), tcp.src_port()),
        SocketAddrV4::new(ip.dst_addr(), tcp.dst_port()),
    ))
}

/// Starts a non-blocking connect.
fn dial(destination: SocketAddrV4) -> io::Result<TcpStream> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    match socket.connect(&SocketAddr::V4(destination).into()) {
        Ok(()) => {}
        Err(e)
            if e.raw_os_error() == Some(libc::EINPROGRESS)
                || e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
    }
    let stream = TcpStream::from(socket);
    // The guest's own stack already decided how to batch its writes.
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// Whether a non-blocking connect finished. `Ok(false)` means not yet.
fn dial_finished(stream: &TcpStream) -> io::Result<bool> {
    if let Some(error) = stream.take_error()? {
        return Err(error);
    }
    match stream.peer_addr() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(false),
        Err(e) => Err(e),
    }
}

/// Moves bytes both ways between a guest connection and its destination until
/// one side would block. An error means the destination's socket failed.
fn relay(
    socket: &mut tcp::Socket,
    stream: &mut TcpStream,
    readable: &mut bool,
    writable: &mut bool,
    eof: &mut bool,
    shut: &mut bool,
    stats: &Stats,
) -> io::Result<()> {
    // Guest to destination.
    while *writable && socket.can_recv() {
        let wrote = socket.recv(|data| match stream.write(data) {
            Ok(n) => (n, Ok(n)),
            Err(e) => (0, Err(e)),
        });
        match wrote {
            Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(Ok(n)) => bump(&stats.tcp_bytes_up, n as u64),
            Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => *writable = false,
            Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => break,
        }
    }

    // The guest sent its FIN and everything before it has been passed on.
    if !*shut && !socket.may_recv() && !socket.can_recv() {
        let _ = stream.shutdown(Shutdown::Write);
        *shut = true;
    }

    // Destination to guest.
    while *readable && !*eof && socket.can_send() {
        let read = socket.send(|space| {
            if space.is_empty() {
                return (0, Err(io::ErrorKind::WouldBlock.into()));
            }
            match stream.read(space) {
                Ok(n) => (n, Ok(n)),
                Err(e) => (0, Err(e)),
            }
        });
        match read {
            Ok(Ok(0)) => {
                *eof = true;
                // Queues a FIN behind whatever is still in the send buffer.
                socket.close();
            }
            Ok(Ok(n)) => bump(&stats.tcp_bytes_down, n as u64),
            Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => *readable = false,
            Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => break,
        }
    }
    Ok(())
}

impl Stack {
    pub(crate) fn new(
        config: StackConfig,
        vm_socket: UnixStream,
        stats: Arc<Stats>,
    ) -> io::Result<Self> {
        if config.prefix_len == 0 || config.prefix_len > 30 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bad guest network prefix length {}", config.prefix_len),
            ));
        }
        let mut link = VmLink::new(vm_socket)?;
        let epoch = Instant::now();

        let mut iface_config = Config::new(HardwareAddress::Ethernet(EthernetAddress(
            config.gateway_mac,
        )));
        // Seeds initial sequence numbers.
        iface_config.random_seed = RandomState::new().build_hasher().finish();
        let mut iface = Interface::new(iface_config, &mut link, SmolInstant::from_micros(0));
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(
                    IpAddress::Ipv4(config.gateway),
                    config.prefix_len,
                ))
                .expect("a fresh interface has room for one address");
        });
        // Accept packets for every destination, not only the gateway. This is
        // what lets the stack stand in for the whole internet.
        iface.set_any_ip(true);

        let mut sockets = SocketSet::new(Vec::new());
        let mut dns = udp::Socket::new(
            udp::PacketBuffer::new(
                vec![udp::PacketMetadata::EMPTY; MAX_DNS_QUERIES],
                vec![0; MAX_DNS_QUERIES * 512],
            ),
            udp::PacketBuffer::new(
                vec![udp::PacketMetadata::EMPTY; MAX_DNS_QUERIES],
                vec![0; MAX_DNS_QUERIES * 1024],
            ),
        );
        dns.bind(DNS_PORT)
            .map_err(|e| io::Error::other(format!("binding the DNS socket: {e}")))?;
        let dns = sockets.add(dns);

        let mask = u32::MAX << (32 - u32::from(config.prefix_len));
        let guest_network = (
            Ipv4Addr::from(u32::from(config.gateway) & mask),
            config.prefix_len,
        );

        Ok(Stack {
            config,
            guest_network,
            link,
            iface,
            sockets,
            dns,
            conns: Vec::new(),
            queries: Vec::new(),
            stats,
            epoch,
        })
    }

    fn smol_now(&self) -> SmolInstant {
        SmolInstant::from_micros(self.epoch.elapsed().as_micros() as i64)
    }

    fn run(&mut self) -> io::Result<()> {
        loop {
            let timeout = self.next_timeout();
            let link_readable = self.wait(timeout)?;
            if !self.turn(link_readable)? {
                // The VMM closed its end: the guest is gone.
                return Ok(());
            }
        }
    }

    /// One pass over everything that is ready. Returns `false` when the
    /// guest's link has closed.
    pub(crate) fn turn(&mut self, link_readable: bool) -> io::Result<bool> {
        if link_readable && !self.ingest()? {
            return Ok(false);
        }

        let now = self.smol_now();
        self.iface.poll(now, &mut self.link, &mut self.sockets);
        // A connection that changes state may have work waiting for its new
        // state, most often bytes the guest sent while its destination was
        // still being dialed. Nothing else would wake the loop for those, so
        // go round again until every connection has settled.
        while self.service_tcp() {}
        self.service_dns();
        // A second pass sends what the relays just queued, and the resets
        // and window updates they caused.
        let now = self.smol_now();
        self.iface.poll(now, &mut self.link, &mut self.sockets);
        self.link.flush()?;
        self.reap();
        self.publish_link_stats();
        Ok(true)
    }

    /// How many connections have a live socket to their destination.
    #[cfg(test)]
    pub(crate) fn connected(&self) -> usize {
        self.conns
            .iter()
            .filter(|conn| matches!(conn.host, Host::Connected { .. }))
            .count()
    }

    fn publish_link_stats(&self) {
        let set = |counter: &AtomicU64, value: u64| counter.store(value, Ordering::Relaxed);
        set(&self.stats.frames_from_guest, self.link.frames_from_guest);
        set(&self.stats.frames_to_guest, self.link.frames_to_guest);
        set(&self.stats.bytes_from_guest, self.link.bytes_from_guest);
        set(&self.stats.bytes_to_guest, self.link.bytes_to_guest);
    }

    /// How long the loop may sleep: until smoltcp's next timer or the nearest
    /// deadline of ours.
    fn next_timeout(&mut self) -> Duration {
        let now = Instant::now();
        let mut timeout = IDLE_POLL;
        if let Some(delay) = self.iface.poll_delay(self.smol_now(), &self.sockets) {
            timeout = timeout.min(Duration::from_micros(delay.total_micros()));
        }
        for conn in &self.conns {
            let deadline = match &conn.host {
                Host::Pending => conn.created + HANDSHAKE_TIMEOUT,
                Host::Connecting { since, .. } => *since + DIAL_TIMEOUT,
                _ => continue,
            };
            timeout = timeout.min(deadline.saturating_duration_since(now));
        }
        for query in &self.queries {
            timeout = timeout.min(query.deadline.saturating_duration_since(now));
        }
        if self.link.has_frames_it_can_process() {
            // Frames were held back while the queue towards the guest was
            // full, and it has room again. No file descriptor will say so.
            timeout = Duration::ZERO;
        } else if self.link.wants_write() {
            // smoltcp asks to be polled at once while it has data it cannot
            // hand to a full link. The link's own writability is the event
            // to wait for, so do not spin on that request.
            timeout = timeout.max(Duration::from_millis(1));
        }
        timeout
    }

    /// Sleeps in poll(2) until something is ready or `timeout` passes, and
    /// records readiness on the connections and queries. Returns whether the
    /// guest link has something to read.
    pub(crate) fn wait(&mut self, timeout: Duration) -> io::Result<bool> {
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(1 + self.conns.len());
        let mut tokens: Vec<Token> = Vec::with_capacity(fds.capacity());
        let mut watch = |fd: RawFd, events: libc::c_short, token: Token| {
            fds.push(libc::pollfd {
                fd,
                events,
                revents: 0,
            });
            tokens.push(token);
        };

        let mut link_events = 0;
        if self.link.wants_read() {
            link_events |= libc::POLLIN;
        }
        if self.link.wants_write() {
            link_events |= libc::POLLOUT;
        }
        watch(self.link.socket().as_raw_fd(), link_events, Token::Vm);

        for (index, conn) in self.conns.iter().enumerate() {
            match &conn.host {
                Host::Connecting { stream, ready, .. } if !ready => {
                    watch(stream.as_raw_fd(), libc::POLLOUT, Token::Conn(index));
                }
                Host::Connected {
                    stream,
                    readable,
                    writable,
                    eof,
                    ..
                } => {
                    let mut events = 0;
                    if !readable && !eof {
                        events |= libc::POLLIN;
                    }
                    if !writable {
                        events |= libc::POLLOUT;
                    }
                    // A socket with nothing to ask for is left out entirely.
                    // poll(2) reports hangups whether asked or not, and one
                    // that cannot be acted on yet would spin the loop.
                    if events != 0 {
                        watch(stream.as_raw_fd(), events, Token::Conn(index));
                    }
                }
                _ => {}
            }
        }
        for (index, query) in self.queries.iter().enumerate() {
            if !query.readable {
                watch(query.socket.as_raw_fd(), libc::POLLIN, Token::Dns(index));
            }
        }

        // Round up, so a sub-millisecond timer does not become a busy loop.
        let millis = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as libc::c_int;
        // SAFETY: `fds` is a valid array of the length passed.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }

        const FAILED: libc::c_short = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
        let mut link_readable = false;
        for (fd, token) in fds.iter().zip(tokens) {
            if fd.revents == 0 {
                continue;
            }
            let input = fd.revents & (libc::POLLIN | FAILED) != 0;
            let output = fd.revents & (libc::POLLOUT | FAILED) != 0;
            match token {
                Token::Vm => link_readable = input,
                Token::Conn(index) => match &mut self.conns[index].host {
                    Host::Connecting { ready, .. } => *ready = true,
                    Host::Connected {
                        readable, writable, ..
                    } => {
                        *readable |= input;
                        *writable |= output;
                    }
                    _ => {}
                },
                Token::Dns(index) => self.queries[index].readable = true,
            }
        }
        Ok(link_readable)
    }

    /// Reads frames from the guest. Returns `false` when the link has closed.
    fn ingest(&mut self) -> io::Result<bool> {
        let mut syns = Vec::new();
        let open = self.link.read_frames(|frame| {
            if let Some(endpoints) = tcp_syn(frame) {
                syns.push(endpoints);
            }
        })?;
        for (source, destination) in syns {
            self.on_syn(source, destination);
        }
        Ok(open)
    }

    /// Gives a new guest connection a socket to land on. Without one, smoltcp
    /// answers the SYN with a reset, which is how a refusal reaches the guest.
    fn on_syn(&mut self, source: SocketAddrV4, destination: SocketAddrV4) {
        if let Some(index) = self
            .conns
            .iter()
            .position(|c| c.source == source && c.destination == destination)
        {
            let state = self
                .sockets
                .get::<tcp::Socket>(self.conns[index].handle)
                .state();
            if !matches!(state, tcp::State::Closed | tcp::State::TimeWait) {
                // A retransmitted SYN, or a segment for a live connection.
                return;
            }
            // The guest reused the port pair of a connection that is over.
            let old = self.conns.swap_remove(index);
            self.sockets.remove(old.handle);
        }

        if !self
            .config
            .egress
            .allows(*destination.ip(), self.guest_network)
            || self.conns.len() >= MAX_CONNECTIONS
            || destination.port() == 0
        {
            bump(&self.stats.tcp_denied, 1);
            return;
        }

        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
            tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
        );
        // The destination's stack already paced these bytes.
        socket.set_nagle_enabled(false);
        let endpoint = IpListenEndpoint {
            addr: Some(IpAddress::Ipv4(*destination.ip())),
            port: destination.port(),
        };
        if socket.listen(endpoint).is_err() {
            bump(&self.stats.tcp_denied, 1);
            return;
        }
        self.conns.push(Conn {
            handle: self.sockets.add(socket),
            source,
            destination,
            created: Instant::now(),
            host: Host::Pending,
        });
    }

    /// Advances every connection by one step. Returns whether any of them
    /// moved to a different stage, in which case another pass is due.
    fn service_tcp(&mut self) -> bool {
        let now = Instant::now();
        let stats = &*self.stats;
        let mut moved = false;
        for conn in &mut self.conns {
            let socket = self.sockets.get_mut::<tcp::Socket>(conn.handle);
            let state = socket.state();
            // Reset the guest's side and give up on this connection.
            let fail = |socket: &mut tcp::Socket| {
                bump(&stats.tcp_dial_failed, 1);
                socket.abort();
                Host::Done
            };

            let before = std::mem::discriminant(&conn.host);
            conn.host = match std::mem::replace(&mut conn.host, Host::Done) {
                Host::Pending => match state {
                    tcp::State::Listen | tcp::State::SynReceived => {
                        if now.duration_since(conn.created) > HANDSHAKE_TIMEOUT {
                            socket.abort();
                            Host::Done
                        } else {
                            Host::Pending
                        }
                    }
                    tcp::State::Closed => Host::Done,
                    // The guest's handshake is complete. Only now is the real
                    // destination dialed.
                    _ => match dial(conn.destination) {
                        Ok(stream) => {
                            bump(&stats.tcp_accepted, 1);
                            Host::Connecting {
                                stream,
                                since: now,
                                ready: false,
                            }
                        }
                        Err(_) => fail(socket),
                    },
                },
                // The guest gave up, or reset, while we held its connection.
                Host::Connecting { .. } | Host::Connected { .. } if state == tcp::State::Closed => {
                    Host::Done
                }
                Host::Connecting {
                    stream,
                    since,
                    ready: true,
                } => match dial_finished(&stream) {
                    Ok(true) => Host::Connected {
                        stream,
                        readable: false,
                        writable: true,
                        eof: false,
                        shut: false,
                    },
                    Ok(false) => Host::Connecting {
                        stream,
                        since,
                        ready: false,
                    },
                    Err(_) => fail(socket),
                },
                Host::Connecting { since, .. } if now.duration_since(since) > DIAL_TIMEOUT => {
                    fail(socket)
                }
                waiting @ Host::Connecting { .. } => waiting,
                Host::Connected {
                    mut stream,
                    mut readable,
                    mut writable,
                    mut eof,
                    mut shut,
                } => {
                    let relayed = relay(
                        socket,
                        &mut stream,
                        &mut readable,
                        &mut writable,
                        &mut eof,
                        &mut shut,
                        stats,
                    );
                    if relayed.is_err() {
                        socket.abort();
                        Host::Done
                    } else if eof && shut {
                        // Both directions are finished. smoltcp still owns
                        // whatever is left in its send buffer.
                        Host::Done
                    } else {
                        Host::Connected {
                            stream,
                            readable,
                            writable,
                            eof,
                            shut,
                        }
                    }
                }
                Host::Done => Host::Done,
            };
            moved |= std::mem::discriminant(&conn.host) != before;
        }
        moved
    }

    /// Drops connections whose smoltcp socket has fully closed. Runs after
    /// the interface was polled, so a pending reset has already been sent.
    fn reap(&mut self) {
        let sockets = &mut self.sockets;
        self.conns.retain(|conn| {
            let closed = sockets.get::<tcp::Socket>(conn.handle).state() == tcp::State::Closed;
            if closed {
                sockets.remove(conn.handle);
            }
            !closed
        });
    }

    fn upstream_socket(&self, upstream: usize, payload: &[u8]) -> io::Result<UdpSocket> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_nonblocking(true)?;
        socket.connect(self.config.dns_upstream[upstream])?;
        socket.send(payload)?;
        Ok(socket)
    }

    fn service_dns(&mut self) {
        let now = Instant::now();
        let gateway = IpAddress::Ipv4(self.config.gateway);

        // New queries from the guest.
        loop {
            let socket = self.sockets.get_mut::<udp::Socket>(self.dns);
            let Ok((payload, meta)) = socket.recv() else {
                break;
            };
            // Only the gateway is a resolver. The interface accepts packets
            // for every address, so a query to any other server lands here
            // too, and is dropped.
            if meta.local_address != Some(gateway)
                || self.queries.len() >= MAX_DNS_QUERIES
                || self.config.dns_upstream.is_empty()
            {
                bump(&self.stats.dns_dropped, 1);
                continue;
            }
            let (payload, guest) = (payload.to_vec(), meta.endpoint);
            bump(&self.stats.dns_queries, 1);
            if let Ok(socket) = self.upstream_socket(0, &payload) {
                self.queries.push(DnsQuery {
                    socket,
                    guest,
                    payload,
                    upstream: 0,
                    deadline: now + DNS_TIMEOUT,
                    readable: false,
                });
            }
        }

        // Answers from upstream, and queries that ran out of time.
        let mut index = 0;
        while index < self.queries.len() {
            let mut finished = false;
            if self.queries[index].readable {
                let mut answer = [0u8; MAX_DNS_MESSAGE];
                match self.queries[index].socket.recv(&mut answer) {
                    Ok(len) => {
                        let mut meta = udp::UdpMetadata::from(self.queries[index].guest);
                        meta.local_address = Some(gateway);
                        let socket = self.sockets.get_mut::<udp::Socket>(self.dns);
                        if socket.send_slice(&answer[..len], meta).is_ok() {
                            bump(&self.stats.dns_answers, 1);
                        }
                        finished = true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        self.queries[index].readable = false;
                    }
                    // For example an ICMP error from a resolver that is not
                    // there. Fall through to the next one.
                    Err(_) => self.queries[index].deadline = now,
                }
            }
            if !finished && now >= self.queries[index].deadline {
                let upstream = self.queries[index].upstream + 1;
                let retry = (upstream < self.config.dns_upstream.len())
                    .then(|| {
                        self.upstream_socket(upstream, &self.queries[index].payload)
                            .ok()
                    })
                    .flatten();
                match retry {
                    Some(socket) => {
                        let query = &mut self.queries[index];
                        query.socket = socket;
                        query.upstream = upstream;
                        query.deadline = now + DNS_TIMEOUT;
                        query.readable = false;
                    }
                    None => finished = true,
                }
            }
            if finished {
                self.queries.swap_remove(index);
            } else {
                index += 1;
            }
        }
    }
}
