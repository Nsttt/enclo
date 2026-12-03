//! What a stream socket's peer has done, asked without blocking.
//!
//! A peer can be quiet, have shut only its sending side, or be gone. The
//! two questions here tell those apart: [`peer_closed`] is whether reading
//! has reached the end, and [`hung_up`] is whether the peer can no longer
//! read what is sent to it.

use crate::poll::{AsRawSock, IN, PollFd, RawSock, poll};
use std::time::Duration;

/// Whether reading `sock` has reached the end of the stream: the peer shut
/// its sending side or is gone, and sent nothing that is still unread.
pub fn peer_closed(sock: &impl AsRawSock) -> bool {
    let sock = sock.as_raw_sock();
    let mut fds = [PollFd::new(sock, IN)];
    if !matches!(poll(&mut fds, Some(Duration::ZERO)), Ok(n) if n > 0) {
        return false;
    }
    match peek(sock) {
        Ok(n) => n == 0,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    }
}

/// Reads at most one byte without taking it. Only called once poll said
/// the socket is readable, so it does not block.
#[cfg(unix)]
fn peek(sock: RawSock) -> std::io::Result<usize> {
    let mut byte = 0u8;
    // SAFETY: recv writes at most one byte to `byte` and keeps no pointer.
    let peeked = unsafe {
        libc::recv(
            sock,
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if peeked < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(peeked as usize)
}

#[cfg(windows)]
fn peek(sock: RawSock) -> std::io::Result<usize> {
    use windows_sys::Win32::Networking::WinSock::{MSG_PEEK, SOCKET_ERROR, WSAGetLastError, recv};
    let mut byte = 0u8;
    // SAFETY: recv writes at most one byte to `byte` and keeps no pointer.
    let peeked = unsafe { recv(sock as usize, &mut byte, 1, MSG_PEEK) };
    if peeked == SOCKET_ERROR {
        // SAFETY: no arguments.
        return Err(std::io::Error::from_raw_os_error(unsafe {
            WSAGetLastError()
        }));
    }
    Ok(peeked as usize)
}

/// Whether the peer can no longer read what is sent to it. A peer that only
/// shut its own sending side still can, and is still waiting.
///
/// The hosts tell it apart differently. On macOS `poll` reports a hang up
/// for both, but a write of nothing fails with EPIPE only when the peer is
/// gone. On Linux that write succeeds either way, and `poll` reports
/// POLLHUP only once both directions are shut.
///
/// Windows cannot tell them apart: `WSAPoll` reports POLLHUP for both, and
/// a write of nothing succeeds for both. There a peer that shut its sending
/// side has hung up, so a client that means to keep reading must not shut
/// it.
#[cfg(target_os = "macos")]
pub fn hung_up(sock: &impl AsRawSock) -> bool {
    // SAFETY: a send of no bytes reads nothing from the pointer. The
    // process ignores SIGPIPE, as Rust programs do, so a peer that is gone
    // gives EPIPE and no signal.
    let sent = unsafe {
        libc::send(
            sock.as_raw_sock(),
            [0u8; 1].as_ptr().cast(),
            0,
            libc::MSG_DONTWAIT,
        )
    };
    sent < 0
        && !matches!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        )
}

/// Whether the peer can no longer read what is sent to it. See the macOS
/// version for why there are two.
#[cfg(not(target_os = "macos"))]
pub fn hung_up(sock: &impl AsRawSock) -> bool {
    use crate::poll::FAILED;
    // Asking for nothing is enough on Linux, where hangups come regardless.
    // WSAPoll wants something asked for, and IN is the least that is: what
    // it reports is the same hangup.
    let events = if cfg!(windows) { IN } else { 0 };
    let mut fds = [PollFd::new(sock.as_raw_sock(), events)];
    matches!(poll(&mut fds, Some(Duration::ZERO)), Ok(n) if n > 0) && fds[0].revents & FAILED != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UnixStream;
    use std::io::{Read, Write};

    #[test]
    fn a_closed_peer_is_told_from_a_quiet_one_and_from_one_that_wrote() {
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        assert!(!peer_closed(&ours));
        theirs.write_all(b"hello").unwrap();
        assert!(!peer_closed(&ours));
        drop(theirs);
        // Data that was sent before the hangup is still there to read.
        assert!(!peer_closed(&ours));
        let mut buffer = [0u8; 5];
        ours.read_exact(&mut buffer).unwrap();
        assert!(peer_closed(&ours));
    }

    #[test]
    fn a_peer_that_only_shut_its_sending_side_has_not_hung_up() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        assert!(!hung_up(&ours));
        theirs.shutdown(std::net::Shutdown::Write).unwrap();
        // It reads as the end of the stream, and the peer still listens,
        // which Windows cannot see: see `hung_up`.
        assert!(peer_closed(&ours));
        assert_eq!(hung_up(&ours), cfg!(windows));
        drop(theirs);
        assert!(hung_up(&ours));
    }
}
