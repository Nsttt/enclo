//! End-to-end tests of the stack without a VM.
//!
//! A second smoltcp interface plays the guest. It speaks the same length-
//! prefixed framing over the socket pair that libkrun's virtio-net does, so
//! everything from SYN detection to the relay runs for real. Destinations are
//! servers on the host's loopback.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, UdpSocket};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint};

use crate::link::VmLink;
use crate::stack::{Stack, Stats};
use crate::{Egress, Handle, StackConfig, spawn, vm_socket_pair};

const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 60, 0, 1);
const GUEST: Ipv4Addr = Ipv4Addr::new(10, 60, 0, 2);
const PREFIX_LEN: u8 = 24;
const PATIENCE: Duration = Duration::from_secs(10);

struct Guest {
    link: VmLink,
    iface: Interface,
    sockets: SocketSet<'static>,
    epoch: Instant,
}

impl Guest {
    fn new(socket: UnixStream) -> Guest {
        let mut link = VmLink::new(socket).unwrap();
        let mac = EthernetAddress([0x02, 0, 0, 0, 0, 0x02]);
        let mut config = Config::new(HardwareAddress::Ethernet(mac));
        config.random_seed = 0x5eed;
        let mut iface = Interface::new(config, &mut link, SmolInstant::from_micros(0));
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(IpAddress::Ipv4(GUEST), PREFIX_LEN))
                .unwrap();
        });
        iface.routes_mut().add_default_ipv4_route(GATEWAY).unwrap();
        Guest {
            link,
            iface,
            sockets: SocketSet::new(Vec::new()),
            epoch: Instant::now(),
        }
    }

    fn poll(&mut self) {
        self.poll_with(|_| {});
    }

    /// Like `poll`, but `hook` runs after incoming frames were processed and
    /// before anything is written to the link. What it sends leaves in the
    /// same write as the frames that processing produced.
    fn poll_with(&mut self, hook: impl FnOnce(&mut Guest)) {
        assert!(self.link.read_frames(|_| {}).unwrap(), "stack hung up");
        let now = SmolInstant::from_micros(self.epoch.elapsed().as_micros() as i64);
        self.iface.poll(now, &mut self.link, &mut self.sockets);
        hook(self);
        self.iface.poll(now, &mut self.link, &mut self.sockets);
        self.link.flush().unwrap();
    }

    /// Polls until `done` says so. Panics with `what` if it takes too long.
    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Guest) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.poll();
            if done(self) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_micros(200));
        }
    }

    fn tcp_connect(&mut self, to: SocketAddrV4, local_port: u16) -> SocketHandle {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 64 * 1024]),
            tcp::SocketBuffer::new(vec![0; 64 * 1024]),
        );
        let remote = IpEndpoint::new(IpAddress::Ipv4(*to.ip()), to.port());
        socket
            .connect(self.iface.context(), remote, local_port)
            .unwrap();
        self.sockets.add(socket)
    }

    fn tcp(&mut self, handle: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut(handle)
    }
}

fn config(egress: Egress, dns_upstream: Vec<SocketAddrV4>) -> StackConfig {
    StackConfig {
        gateway: GATEWAY,
        prefix_len: PREFIX_LEN,
        gateway_mac: [0x02, 0, 0, 0, 0, 0x01],
        dns_upstream,
        egress,
    }
}

fn start(egress: Egress, dns_upstream: Vec<SocketAddrV4>) -> (Guest, Handle) {
    let (vmm_end, stack_end) = vm_socket_pair().unwrap();
    let handle = spawn(config(egress, dns_upstream), stack_end).unwrap();
    (Guest::new(UnixStream::from(vmm_end)), handle)
}

fn loopback(port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
}

/// A server that echoes one connection until its peer stops sending.
fn echo_server() -> (SocketAddrV4, thread::JoinHandle<u64>) {
    let listener = TcpListener::bind(loopback(0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut total = 0u64;
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            stream.write_all(&buf[..n]).unwrap();
            total += n as u64;
        }
        stream.shutdown(Shutdown::Write).unwrap();
        total
    });
    (loopback(port), server)
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn tcp_relays_both_ways_and_closes_cleanly() {
    let (server_addr, server) = echo_server();
    let (mut guest, stack) = start(Egress::Open, Vec::new());
    let handle = guest.tcp_connect(server_addr, 40_000);

    // More than every buffer on the path, so flow control has to work in both
    // directions for this to finish.
    let sent = pattern(3 * 1024 * 1024);
    let mut received = Vec::with_capacity(sent.len());
    let mut offset = 0;
    guest.until("the echo to come back", |guest| {
        let socket = guest.tcp(handle);
        if offset < sent.len() && socket.can_send() {
            offset += socket.send_slice(&sent[offset..]).unwrap();
            if offset == sent.len() {
                socket.close();
            }
        }
        while socket.can_recv() {
            socket
                .recv(|data| {
                    received.extend_from_slice(data);
                    (data.len(), ())
                })
                .unwrap();
        }
        // The server's FIN arrives after the last echoed byte.
        received.len() == sent.len() && !socket.may_recv()
    });

    assert!(received == sent, "echoed bytes differ from what was sent");
    assert_eq!(server.join().unwrap(), sent.len() as u64);

    let stats = stack.stats();
    assert_eq!(stats.tcp_accepted, 1);
    assert_eq!(stats.tcp_denied, 0);
    assert_eq!(stats.tcp_dial_failed, 0);
    assert_eq!(stats.tcp_bytes_up, sent.len() as u64);
    assert_eq!(stats.tcp_bytes_down, sent.len() as u64);

    drop(guest);
    stack.join().unwrap();
}

#[test]
fn bytes_that_arrive_during_the_dial_go_out_when_it_completes() {
    // A client that speaks first and then stays quiet, like a TLS handshake.
    // Its bytes reach the stack while the real destination is still being
    // dialed. They have to go out in the same pass that sees the dial
    // complete: afterwards nothing else is guaranteed to wake the stack.
    //
    // The stack is stepped by hand here, so the check does not depend on how
    // fast loopback is.
    let (server_addr, _server) = echo_server();
    let (vmm_end, stack_end) = vm_socket_pair().unwrap();
    let stats = Arc::new(Stats::default());
    let mut stack = Stack::new(
        config(Egress::Open, Vec::new()),
        UnixStream::from(stack_end),
        stats.clone(),
    )
    .unwrap();
    let mut guest = Guest::new(UnixStream::from(vmm_end));
    let handle = guest.tcp_connect(server_addr, 40_004);

    let deadline = Instant::now() + PATIENCE;
    let mut sent = false;
    loop {
        // Queue the request in the same batch as the ACK that completes the
        // handshake, so the stack holds it before it has begun to dial.
        guest.poll_with(|guest| {
            let socket = guest.tcp(handle);
            if !sent && socket.can_send() {
                sent = socket.send_slice(b"hello") == Ok(5);
            }
        });

        let was_connected = stack.connected();
        let link_readable = stack.wait(Duration::ZERO).unwrap();
        assert!(stack.turn(link_readable).unwrap());
        if was_connected == 0 && stack.connected() == 1 {
            assert!(sent, "the dial finished before the guest could speak");
            assert_eq!(
                stats.snapshot().tcp_bytes_up,
                5,
                "bytes buffered during the dial were left waiting"
            );
            break;
        }

        assert!(Instant::now() < deadline, "the dial never completed");
        thread::sleep(Duration::from_micros(200));
    }
}

#[test]
fn public_egress_refuses_loopback_before_dialing() {
    let listener = TcpListener::bind(loopback(0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server_addr = loopback(listener.local_addr().unwrap().port());

    let (mut guest, stack) = start(Egress::Public, Vec::new());
    let handle = guest.tcp_connect(server_addr, 40_001);
    guest.until("the connection to be refused", |guest| {
        guest.tcp(handle).state() == tcp::State::Closed
    });

    // Refused at the SYN: the guest never got a handshake, and the host
    // never saw a connection.
    assert!(listener.accept().is_err());
    let stats = stack.stats();
    assert_eq!(stats.tcp_denied, 1);
    assert_eq!(stats.tcp_accepted, 0);
}

#[test]
fn the_guest_network_is_never_dialed_even_when_open() {
    let (mut guest, stack) = start(Egress::Open, Vec::new());
    let handle = guest.tcp_connect(SocketAddrV4::new(GATEWAY, 8080), 40_002);
    guest.until("the connection to be refused", |guest| {
        guest.tcp(handle).state() == tcp::State::Closed
    });
    assert_eq!(stack.stats().tcp_denied, 1);
    assert_eq!(stack.stats().tcp_accepted, 0);
}

#[test]
fn a_failed_dial_resets_the_guest() {
    // Bind and drop, to get a port nothing is listening on.
    let dead = loopback(
        TcpListener::bind(loopback(0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port(),
    );

    let (mut guest, stack) = start(Egress::Open, Vec::new());
    let handle = guest.tcp_connect(dead, 40_003);
    let mut was_established = false;
    guest.until("the connection to be reset", |guest| {
        let state = guest.tcp(handle).state();
        was_established |= state == tcp::State::Established;
        state == tcp::State::Closed
    });

    // The stack answers the guest's handshake before it dials, so the guest
    // sees a connection that opens and is then reset.
    assert!(was_established);
    let stats = stack.stats();
    assert_eq!(stats.tcp_accepted, 1);
    assert_eq!(stats.tcp_dial_failed, 1);
}

#[test]
fn dns_goes_to_the_gateway_and_nowhere_else() {
    let upstream = UdpSocket::bind(loopback(0)).unwrap();
    let upstream_addr = loopback(upstream.local_addr().unwrap().port());
    thread::spawn(move || {
        let mut buf = [0u8; 512];
        while let Ok((len, from)) = upstream.recv_from(&mut buf) {
            let mut answer = b"answer:".to_vec();
            answer.extend_from_slice(&buf[..len]);
            upstream.send_to(&answer, from).unwrap();
        }
    });

    let (mut guest, stack) = start(Egress::Public, vec![upstream_addr]);
    let mut socket = udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
    );
    socket.bind(5353).unwrap();
    let handle = guest.sockets.add(socket);

    // A query to some other resolver is swallowed. Sent first, so that by the
    // time the real answer is back this one has certainly been processed.
    let elsewhere = IpEndpoint::new(IpAddress::Ipv4(Ipv4Addr::new(9, 9, 9, 9)), 53);
    let gateway = IpEndpoint::new(IpAddress::Ipv4(GATEWAY), 53);
    let mut sent = 0;
    let mut answers = Vec::new();
    guest.until("the forwarded answer", |guest| {
        let socket = guest.sockets.get_mut::<udp::Socket>(handle);
        if sent == 0 && socket.send_slice(b"elsewhere", elsewhere).is_ok() {
            sent = 1;
        } else if sent == 1 && socket.send_slice(b"question", gateway).is_ok() {
            sent = 2;
        }
        while let Ok((data, meta)) = socket.recv() {
            answers.push((data.to_vec(), meta.endpoint));
        }
        !answers.is_empty()
    });

    assert_eq!(answers, vec![(b"answer:question".to_vec(), gateway)]);
    let stats = stack.stats();
    assert_eq!(stats.dns_queries, 1);
    assert_eq!(stats.dns_answers, 1);
    assert_eq!(stats.dns_dropped, 1);
}

#[test]
fn dns_falls_back_to_the_next_resolver() {
    // The first resolver is a port nothing listens on.
    let dead = loopback(
        UdpSocket::bind(loopback(0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port(),
    );
    let live = UdpSocket::bind(loopback(0)).unwrap();
    let live_addr = loopback(live.local_addr().unwrap().port());
    thread::spawn(move || {
        let mut buf = [0u8; 512];
        while let Ok((len, from)) = live.recv_from(&mut buf) {
            live.send_to(&buf[..len], from).unwrap();
        }
    });

    let (mut guest, stack) = start(Egress::Public, vec![dead, live_addr]);
    let mut socket = udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
    );
    socket.bind(5354).unwrap();
    let handle = guest.sockets.add(socket);

    let gateway = IpEndpoint::new(IpAddress::Ipv4(GATEWAY), 53);
    let mut sent = false;
    let mut answer = None;
    guest.until("an answer from the second resolver", |guest| {
        let socket = guest.sockets.get_mut::<udp::Socket>(handle);
        if !sent {
            sent = socket.send_slice(b"question", gateway).is_ok();
        }
        if let Ok((data, _)) = socket.recv() {
            answer = Some(data.to_vec());
        }
        answer.is_some()
    });

    assert_eq!(answer.as_deref(), Some(&b"question"[..]));
    assert_eq!(stack.stats().dns_answers, 1);
}
