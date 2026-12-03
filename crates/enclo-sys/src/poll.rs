//! Waiting on several sockets at once: `poll(2)` on Unix, `WSAPoll` on
//! Windows.
//!
//! [`PollFd`] has the layout of both `struct pollfd` and `WSAPOLLFD`, so a
//! slice of them goes to either call as it is. Ask for [`IN`] and [`OUT`]
//! only. A hangup, an error or a closed descriptor comes back in `revents`
//! whether asked for or not, and [`FAILED`] names all three.

use std::io;
use std::time::Duration;

/// A socket as the system names it: a descriptor on Unix, a `SOCKET` on
/// Windows.
#[cfg(unix)]
pub type RawSock = std::os::fd::RawFd;
/// A socket as the system names it: a descriptor on Unix, a `SOCKET` on
/// Windows.
#[cfg(windows)]
pub type RawSock = std::os::windows::io::RawSocket;

#[cfg(unix)]
mod flags {
    pub const IN: i16 = libc::POLLIN;
    pub const OUT: i16 = libc::POLLOUT;
    pub const FAILED: i16 = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
}

#[cfg(windows)]
mod flags {
    use windows_sys::Win32::Networking::WinSock::{
        POLLERR, POLLHUP, POLLNVAL, POLLRDBAND, POLLRDNORM, POLLWRNORM,
    };
    pub const IN: i16 = POLLRDNORM | POLLRDBAND;
    pub const OUT: i16 = POLLWRNORM;
    pub const FAILED: i16 = POLLERR | POLLHUP | POLLNVAL;
}

/// Something to read.
pub const IN: i16 = flags::IN;
/// Room to write, or a connect that finished.
pub const OUT: i16 = flags::OUT;
/// A hangup, an error, or a descriptor that is not open.
pub const FAILED: i16 = flags::FAILED;

/// One socket to wait on.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PollFd {
    pub fd: RawSock,
    pub events: i16,
    pub revents: i16,
}

impl PollFd {
    pub fn new(fd: RawSock, events: i16) -> PollFd {
        PollFd {
            fd,
            events,
            revents: 0,
        }
    }

    /// Whether there is something to read, or nothing will ever be.
    pub fn readable(&self) -> bool {
        self.revents & (IN | FAILED) != 0
    }

    /// Whether there is room to write, or writing will fail.
    pub fn writable(&self) -> bool {
        self.revents & (OUT | FAILED) != 0
    }

    /// Whether the socket hung up or failed.
    pub fn failed(&self) -> bool {
        self.revents & FAILED != 0
    }
}

/// The name of a socket, for [`PollFd`].
pub trait AsRawSock {
    fn as_raw_sock(&self) -> RawSock;
}

#[cfg(unix)]
impl<T: std::os::fd::AsRawFd> AsRawSock for T {
    fn as_raw_sock(&self) -> RawSock {
        self.as_raw_fd()
    }
}

#[cfg(windows)]
impl<T: std::os::windows::io::AsRawSocket> AsRawSock for T {
    fn as_raw_sock(&self) -> RawSock {
        self.as_raw_socket()
    }
}

/// Waits until one of `fds` is ready or `timeout` passes, `None` waiting
/// for ever, and returns how many are ready. A wait a signal interrupts
/// returns 0. The timeout is rounded up to a millisecond, so a short timer
/// does not become a busy loop.
pub fn poll(fds: &mut [PollFd], timeout: Option<Duration>) -> io::Result<usize> {
    let millis = match timeout {
        Some(timeout) => timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32,
        None => -1,
    };
    for fd in fds.iter_mut() {
        fd.revents = 0;
    }
    match sys_poll(fds, millis) {
        Ok(ready) => Ok(ready),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(0),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn sys_poll(fds: &mut [PollFd], millis: i32) -> io::Result<usize> {
    const _: () = assert!(size_of::<PollFd>() == size_of::<libc::pollfd>());
    // SAFETY: PollFd has the layout of pollfd, and the slice is valid for
    // its length.
    let rc = unsafe { libc::poll(fds.as_mut_ptr().cast(), fds.len() as libc::nfds_t, millis) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(rc as usize)
}

#[cfg(windows)]
fn sys_poll(fds: &mut [PollFd], millis: i32) -> io::Result<usize> {
    use windows_sys::Win32::Networking::WinSock::{
        SOCKET_ERROR, WSAGetLastError, WSAPOLLFD, WSAPoll,
    };
    const _: () = assert!(size_of::<PollFd>() == size_of::<WSAPOLLFD>());
    // WSAPoll refuses an empty set, where poll(2) sleeps.
    if fds.is_empty() {
        if millis >= 0 {
            std::thread::sleep(Duration::from_millis(millis as u64));
        } else {
            loop {
                std::thread::park();
            }
        }
        return Ok(0);
    }
    // SAFETY: PollFd has the layout of WSAPOLLFD, and the slice is valid for
    // its length.
    let rc = unsafe { WSAPoll(fds.as_mut_ptr().cast(), fds.len() as u32, millis) };
    if rc == SOCKET_ERROR {
        // SAFETY: no arguments.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(rc as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UnixStream;
    use std::io::Write;

    #[test]
    fn a_socket_with_data_is_readable_and_an_idle_one_times_out() {
        let (mut a, b) = UnixStream::pair().unwrap();
        let mut fds = [PollFd::new(b.as_raw_sock(), IN)];
        assert_eq!(poll(&mut fds, Some(Duration::from_millis(10))).unwrap(), 0);
        a.write_all(b"x").unwrap();
        assert_eq!(poll(&mut fds, Some(Duration::from_secs(5))).unwrap(), 1);
        assert!(fds[0].readable());
        drop(a);
        let mut out = [PollFd::new(b.as_raw_sock(), OUT)];
        poll(&mut out, Some(Duration::from_secs(5))).unwrap();
        assert!(out[0].writable());
    }
}
