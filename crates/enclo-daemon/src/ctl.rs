//! The client end of a sandbox's control socket, `run/ctl.sock`.
//!
//! A sandbox that is up has a supervisor, `enclo-shim serve`, listening
//! there. Every request this crate makes of a running VM goes through one
//! connection opened here: one request, its reply, and the events or data
//! that follow. What the frames hold is `enclo_ctl`'s, shared with the
//! supervisor. This file adds the two things only a client needs: getting
//! connected, and waiting for a frame no longer than the caller may.
//!
//! Getting connected has one catch, a path too long for `sockaddr_un`,
//! which `enclo_api::unix` handles for this socket and the daemon's.

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use enclo_ctl::{Envelope, Event, Frame, Request, files, read_frame, write_data, write_json};
use serde_json::Value;

/// How long a frame may take to arrive once its first byte has. A peer
/// that stops in the middle of one is stuck, and the connection is of no
/// further use.
const FRAME_PATIENCE: Duration = Duration::from_secs(30);

/// Connects to the control socket in `run_dir`. `Ok(None)` means nothing
/// listens there: the socket is missing, or its supervisor is gone and the
/// file was left. `timeout` bounds the connect and every later write.
pub fn connect(run_dir: &Path, timeout: Duration) -> io::Result<Option<UnixStream>> {
    enclo_api::unix::connect(run_dir, files::CTL_SOCKET, timeout)
}

/// The longest path `sockaddr_un` takes, without its terminating NUL.
pub use enclo_api::unix::MAX_SOCKET_PATH;

/// One connection to a supervisor, carrying one operation.
pub struct Conn {
    stream: UnixStream,
}

impl Conn {
    /// Connects to the supervisor of the run directory. `Ok(None)` means
    /// there is none listening.
    pub fn open(run_dir: &Path, timeout: Duration) -> io::Result<Option<Conn>> {
        Ok(connect(run_dir, timeout)?.map(|stream| Conn { stream }))
    }

    /// Sends the request, as the operation of this connection.
    pub fn send(&mut self, request: &Request) -> io::Result<()> {
        write_json(&mut self.stream, &Envelope::new(request.clone()))
    }

    /// Sends the request and waits until `deadline` for the reply, which is
    /// returned as it came: a success or a refusal.
    pub fn request(&mut self, request: &Request, deadline: Instant) -> io::Result<Value> {
        self.send(request)?;
        match self.next_json(Some(deadline))? {
            Some(reply) => Ok(reply),
            None => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the sandbox's supervisor did not answer in time",
            )),
        }
    }

    /// The next frame, or `None` when `deadline` passes first. `None` as
    /// the deadline waits for as long as it takes.
    pub fn next_frame(&mut self, deadline: Option<Instant>) -> io::Result<Option<Frame>> {
        if !wait_readable(self.stream.as_raw_fd(), deadline)? {
            return Ok(None);
        }
        // The first byte is there. The rest of the frame comes right after
        // it, or the peer is stuck.
        let _ = self.stream.set_read_timeout(Some(FRAME_PATIENCE));
        read_frame(&mut self.stream).map(Some)
    }

    /// The next JSON frame. Data frames in between are an error: only a
    /// stream carries them, and it reads them with [`Conn::next_frame`].
    pub fn next_json(&mut self, deadline: Option<Instant>) -> io::Result<Option<Value>> {
        match self.next_frame(deadline)? {
            None => Ok(None),
            Some(Frame::Json(value)) => Ok(Some(value)),
            Some(Frame::Eof) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the sandbox's supervisor closed the connection",
            )),
            Some(Frame::Data { .. }) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the sandbox's supervisor sent data where a message belongs",
            )),
        }
    }

    /// The next event, such as the exit of the exec this connection waits
    /// for. `Ok(None)` means the deadline passed first.
    pub fn next_event(&mut self, deadline: Option<Instant>) -> io::Result<Option<Event>> {
        match self.next_json(deadline)? {
            None => Ok(None),
            Some(value) => serde_json::from_value(value).map(Some).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("an event from the supervisor that does not parse: {e}"),
                )
            }),
        }
    }

    /// Sends bytes for a stream's stdin. An empty slice is its end.
    pub fn send_data(&mut self, bytes: &[u8]) -> io::Result<()> {
        for chunk in bytes.chunks(enclo_ctl::DATA_CHUNK) {
            write_data(&mut self.stream, enclo_ctl::CHANNEL_STDIN, chunk)?;
        }
        if bytes.is_empty() {
            write_data(&mut self.stream, enclo_ctl::CHANNEL_STDIN, &[])?;
        }
        Ok(())
    }

    /// The next bytes of a stream's stdout. `Ok(None)` means a JSON frame
    /// came instead, which is left in `json`: the exit event, as a rule.
    pub fn recv_data(
        &mut self,
        deadline: Option<Instant>,
        json: &mut Option<Value>,
    ) -> io::Result<Option<Vec<u8>>> {
        match self.next_frame(deadline)? {
            None => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the sandbox sent nothing in time",
            )),
            Some(Frame::Data { bytes, .. }) => Ok(Some(bytes)),
            Some(Frame::Json(value)) => {
                *json = Some(value);
                Ok(None)
            }
            Some(Frame::Eof) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the sandbox's supervisor closed the connection",
            )),
        }
    }
}

/// Waits until `fd` has something to read, or the deadline passes.
fn wait_readable(fd: RawFd, deadline: Option<Instant>) -> io::Result<bool> {
    loop {
        let timeout = match deadline {
            None => -1,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                // Rounded up, so a wait that has a little time left does not
                // spin.
                let ms = left.as_micros().div_ceil(1000);
                ms.min(i32::MAX as u128) as i32
            }
        };
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd that outlives the call.
        let ready = unsafe { libc::poll(&mut poll, 1, timeout) };
        if ready > 0 {
            // A hangup or an error is readable too: the read says which.
            return Ok(true);
        }
        if ready == 0 {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(false);
            }
            continue;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TempDir, bind_anywhere};
    use std::fs;
    use std::io::{Read, Write};
    use std::thread;

    #[test]
    fn a_short_path_and_a_long_one_both_connect() {
        let short = TempDir::short("ctl-short");
        let long_dir = TempDir::new("ctl-long");
        let mut deep = long_dir.path().to_path_buf();
        while deep.as_os_str().len() < 150 {
            deep.push("deeper-and-deeper");
        }
        fs::create_dir_all(&deep).unwrap();
        assert!(deep.as_os_str().len() >= 150);

        for dir in [short.path(), deep.as_path()] {
            let listener = bind_anywhere(&dir.join(files::CTL_SOCKET));
            let server = thread::spawn(move || {
                let (mut peer, _) = listener.accept().unwrap();
                let mut got = [0u8; 5];
                peer.read_exact(&mut got).unwrap();
                peer.write_all(b"world").unwrap();
                got
            });
            let mut stream = connect(dir, Duration::from_secs(5))
                .unwrap()
                .expect("something listens");
            stream.write_all(b"hello").unwrap();
            let mut back = [0u8; 5];
            stream.read_exact(&mut back).unwrap();
            assert_eq!(&back, b"world");
            assert_eq!(&server.join().unwrap(), b"hello");
        }
    }

    #[test]
    fn a_missing_socket_and_a_refused_one_are_none() {
        let tmp = TempDir::new("ctl-none");
        assert!(
            connect(tmp.path(), Duration::from_secs(1))
                .unwrap()
                .is_none()
        );
        // A directory that is not there either, as for a removed sandbox.
        let gone = tmp.path().join("no-such-run-dir");
        assert!(connect(&gone, Duration::from_secs(1)).unwrap().is_none());
        // A socket file whose listener is gone: what a killed supervisor
        // leaves. Looked at until it is refused, and not once: other tests
        // in this process start children, and a child holds a copy of every
        // open descriptor, the listener's too, from its fork to its exec.
        let refused = |dir: &Path| {
            let until = Instant::now() + Duration::from_secs(10);
            while connect(dir, Duration::from_secs(1)).unwrap().is_some() {
                assert!(
                    Instant::now() < until,
                    "still connects to a closed listener"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };
        let listener = bind_anywhere(&tmp.path().join(files::CTL_SOCKET));
        drop(listener);
        assert!(tmp.path().join(files::CTL_SOCKET).exists());
        refused(tmp.path());

        let short = TempDir::short("ctl-none-short");
        let listener = bind_anywhere(&short.path().join(files::CTL_SOCKET));
        drop(listener);
        refused(short.path());
    }

    #[test]
    fn a_frame_that_does_not_come_is_none_at_the_deadline() {
        let tmp = TempDir::short("ctl-deadline");
        let listener = bind_anywhere(&tmp.path().join(files::CTL_SOCKET));
        let server = thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let request = read_frame(&mut peer).unwrap();
            thread::sleep(Duration::from_millis(150));
            write_json(&mut peer, &serde_json::json!({"ok": true, "running": true})).unwrap();
            thread::sleep(Duration::from_millis(100));
            request
        });
        let mut conn = Conn::open(tmp.path(), Duration::from_secs(1))
            .unwrap()
            .unwrap();
        conn.send(&Request::Wait {
            exec: 3,
            block: true,
        })
        .unwrap();
        let soon = Instant::now() + Duration::from_millis(30);
        assert!(conn.next_json(Some(soon)).unwrap().is_none());
        assert!(Instant::now() >= soon);
        let reply = conn.next_json(None).unwrap().unwrap();
        assert_eq!(reply["running"], true);
        match server.join().unwrap() {
            Frame::Json(value) => {
                assert_eq!(value["op"], "wait");
                assert_eq!(value["v"], 1);
            }
            other => panic!("{other:?}"),
        }
        // The supervisor is gone: the next read says so.
        let err = conn.next_json(None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
