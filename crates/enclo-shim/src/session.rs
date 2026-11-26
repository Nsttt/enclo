//! The shim's side of the agent link: wait for the guest to dial in, configure
//! it, run the spec's commands, and ask it to power off.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use enclo_proto::{
    Body, Configure, ExecStart, Frame, Hello, Network, PROTOCOL_VERSION, Poweroff, Ready,
    RootMount, capability, read_frame, write_frame,
};

use crate::spec::{ExecSpec, Spec};

/// When each stage of the boot was reached, on the host's clock.
#[derive(Debug)]
pub struct BootMarks {
    pub agent_connected: Instant,
    pub hello: Instant,
    pub ready: Instant,
}

#[derive(Debug)]
pub struct ExecResult {
    pub argv: Vec<String>,
    pub code: i32,
    pub signal: i32,
    pub guest_duration: Duration,
    pub host_duration: Duration,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

pub struct Session {
    stream: UnixStream,
    pub marks: BootMarks,
    pub hello: Hello,
    pub ready: Ready,
}

/// Blocks until `fd` is readable or the deadline passes.
fn wait_readable(fd: i32, deadline: Instant) -> io::Result<bool> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // Round up so a sub-millisecond remainder does not spin.
        let millis = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        // SAFETY: `pollfd` is one valid entry and the count says so.
        let rc = unsafe { libc::poll(&mut pollfd, 1, millis) };
        if rc > 0 {
            return Ok(true);
        }
        if rc == 0 {
            if left.is_zero() {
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

/// The agent's stream with one deadline for everything that goes through it.
///
/// A socket timeout bounds a single `read` or `write` call, and moving one
/// frame takes several. A guest that sends a byte just before each timeout,
/// or takes one, would keep the shim waiting for as long as it liked. This
/// counts every call against the same deadline.
struct Until<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl Read for Until<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        match self.stream.read(buf) {
            // What a socket read timeout looks like on Unix.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(io::ErrorKind::TimedOut.into()),
            other => other,
        }
    }
}

impl Write for Until<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_write_timeout(Some(left))?;
        match self.stream.write(buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(io::ErrorKind::TimedOut.into()),
            other => other,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes one frame, giving up at `deadline`. An agent that stops reading
/// fills the socket, and a plain write would then block for good.
fn write_frame_until(stream: &UnixStream, deadline: Instant, frame: &Frame) -> io::Result<()> {
    write_frame(&mut Until { stream, deadline }, frame)
}

/// Reads one frame, giving up at `deadline` however the bytes arrive.
fn read_frame_until(stream: &UnixStream, deadline: Instant) -> io::Result<Option<Frame>> {
    read_frame(&mut Until { stream, deadline })
}

/// Names a frame for an error message without printing what is in it. The
/// agent chooses the contents, and a frame can be a megabyte.
fn kind(frame: &Frame) -> &'static str {
    match &frame.body {
        Some(Body::Hello(_)) => "hello",
        Some(Body::Configure(_)) => "configure",
        Some(Body::Ready(_)) => "ready",
        Some(Body::Error(_)) => "error",
        Some(Body::ExecStart(_)) => "exec start",
        Some(Body::ExecOutput(_)) => "exec output",
        Some(Body::ExecExit(_)) => "exec exit",
        Some(Body::Poweroff(_)) => "poweroff",
        Some(Body::Bye(_)) => "bye",
        None => "an empty frame",
    }
}

/// Text from the agent, cut down to something safe to put in an error
/// message: no control characters, and not much of it.
fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(300).collect()
}

fn timed_out(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::TimedOut
}

impl Session {
    /// Waits for the agent to dial in, then takes it from hello to ready.
    pub fn establish(listener: &UnixListener, spec: &Spec) -> Result<Session> {
        let deadline = Instant::now() + Duration::from_secs(spec.boot_timeout_secs);

        if !wait_readable(listener.as_raw_fd(), deadline)? {
            bail!(
                "the agent did not connect within {}s",
                spec.boot_timeout_secs
            );
        }
        let (stream, _) = listener.accept().context("accepting the agent")?;
        let agent_connected = Instant::now();

        let late = || {
            anyhow!(
                "the agent did not become ready within {}s",
                spec.boot_timeout_secs
            )
        };

        let hello = match read_frame_until(&stream, deadline) {
            Ok(Some(Frame {
                body: Some(Body::Hello(hello)),
                ..
            })) => hello,
            Ok(Some(other)) => bail!("expected hello, got {}", kind(&other)),
            Ok(None) => bail!("the agent hung up before its hello"),
            Err(e) if timed_out(&e) => return Err(late()),
            Err(e) => return Err(e).context("reading the agent's hello"),
        };
        let hello_at = Instant::now();

        if hello.protocol != PROTOCOL_VERSION {
            bail!(
                "agent speaks protocol {}, this shim speaks {PROTOCOL_VERSION}",
                hello.protocol
            );
        }
        if !hello.capabilities.iter().any(|c| c == capability::EXEC) {
            bail!("agent does not offer the {:?} capability", capability::EXEC);
        }

        let clock_unix_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let configure = Configure {
            hostname: spec.hostname.clone(),
            root: Some(RootMount {
                lower_device: "/dev/vdb".to_owned(),
                lower_fstype: "erofs".to_owned(),
                upper_device: "/dev/vdc".to_owned(),
                upper_fstype: "ext4".to_owned(),
            }),
            network: spec.network.as_ref().map(|net| Network {
                interface: "eth0".to_owned(),
                address: net.address.to_string(),
                prefix_len: u32::from(net.prefix_len),
                gateway: net.gateway.to_string(),
                // The shim is the guest's only resolver.
                dns: vec![net.gateway.to_string()],
            }),
            clock_unix_ns,
        };
        match write_frame_until(
            &stream,
            deadline,
            &Frame::control(Body::Configure(configure)),
        ) {
            Ok(()) => {}
            Err(e) if timed_out(&e) => return Err(late()),
            Err(e) => return Err(e).context("sending configure"),
        }

        let ready = match read_frame_until(&stream, deadline) {
            Ok(Some(Frame {
                body: Some(Body::Ready(ready)),
                ..
            })) => ready,
            Ok(Some(Frame {
                body: Some(Body::Error(error)),
                ..
            })) => bail!(
                "the agent could not set up the guest: {}",
                printable(&error.message)
            ),
            Ok(Some(other)) => bail!("expected ready, got {}", kind(&other)),
            Ok(None) => bail!("the agent hung up before it was ready"),
            Err(e) if timed_out(&e) => return Err(late()),
            Err(e) => return Err(e).context("waiting for the agent to be ready"),
        };
        let ready_at = Instant::now();

        Ok(Session {
            stream,
            marks: BootMarks {
                agent_connected,
                hello: hello_at,
                ready: ready_at,
            },
            hello,
            ready,
        })
    }

    /// Runs one command and copies its output to this process's stdout and
    /// stderr as it arrives.
    pub fn exec(&mut self, stream_id: u32, exec: &ExecSpec) -> Result<ExecResult> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(exec.timeout_secs);
        let start = ExecStart {
            argv: exec.argv.clone(),
            env: exec.env.clone(),
            cwd: exec.cwd.clone(),
        };
        let timeout = || anyhow!("{:?} timed out after {}s", exec.argv, exec.timeout_secs);
        match write_frame_until(
            &self.stream,
            deadline,
            &Frame::on(stream_id, Body::ExecStart(start)),
        ) {
            Ok(()) => {}
            Err(e) if timed_out(&e) => return Err(timeout()),
            Err(e) => return Err(e).context("sending exec"),
        }

        let (mut stdout_bytes, mut stderr_bytes) = (0u64, 0u64);
        loop {
            let frame = match read_frame_until(&self.stream, deadline) {
                Ok(Some(frame)) => frame,
                Ok(None) => bail!("the agent hung up while running {:?}", exec.argv),
                Err(e) if timed_out(&e) => return Err(timeout()),
                Err(e) => return Err(e).context("reading from the agent"),
            };
            if frame.stream != stream_id {
                bail!(
                    "agent sent a frame for stream {} while only {stream_id} is open",
                    frame.stream
                );
            }
            match frame.body {
                Some(Body::ExecOutput(output)) => {
                    let len = output.data.len() as u64;
                    if output.fd == 2 {
                        stderr_bytes += len;
                        let mut err = io::stderr().lock();
                        err.write_all(&output.data)?;
                        err.flush()?;
                    } else {
                        stdout_bytes += len;
                        let mut out = io::stdout().lock();
                        out.write_all(&output.data)?;
                        out.flush()?;
                    }
                }
                Some(Body::ExecExit(exit)) => {
                    return Ok(ExecResult {
                        argv: exec.argv.clone(),
                        code: exit.code,
                        signal: exit.signal,
                        guest_duration: Duration::from_nanos(exit.duration_ns),
                        host_duration: started.elapsed(),
                        stdout_bytes,
                        stderr_bytes,
                    });
                }
                _ => bail!("unexpected {} during exec", kind(&frame)),
            }
        }
    }

    /// Asks the agent to sync, unmount, and stop, and waits for it to confirm
    /// the disks are clean. After this returns the guest stops as soon as the
    /// session is dropped.
    pub fn poweroff(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let late = || {
            anyhow!(
                "the agent did not finish powering off within {}s",
                timeout.as_secs()
            )
        };
        match write_frame_until(
            &self.stream,
            deadline,
            &Frame::control(Body::Poweroff(Poweroff {})),
        ) {
            Ok(()) => {}
            Err(e) if timed_out(&e) => return Err(late()),
            Err(e) => return Err(e).context("sending poweroff"),
        }
        match read_frame_until(&self.stream, deadline) {
            Ok(Some(Frame {
                body: Some(Body::Bye(_)),
                ..
            })) => Ok(()),
            Ok(Some(other)) => Err(anyhow!("expected bye, got {}", kind(&other))),
            Ok(None) => Err(anyhow!("the agent hung up before saying bye")),
            Err(e) if timed_out(&e) => Err(late()),
            Err(e) => Err(e).context("waiting for the agent's bye"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use enclo_proto::{Bye, write_frame};

    use super::*;

    fn bye_bytes() -> Vec<u8> {
        let mut wire = Vec::new();
        write_frame(&mut wire, &Frame::control(Body::Bye(Bye {}))).unwrap();
        wire
    }

    #[test]
    fn a_whole_frame_arrives_before_the_deadline() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(&bye_bytes()).unwrap();
        let frame = read_frame_until(&ours, Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(frame, Some(Frame::control(Body::Bye(Bye {}))));
    }

    #[test]
    fn a_trickling_peer_cannot_outlast_the_deadline() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        // One byte every 40 ms. Each byte arrives well inside any per-read
        // timeout, and the frame would take far longer than the deadline.
        let mut wire = bye_bytes();
        wire.extend(bye_bytes());
        wire.extend(bye_bytes());
        let trickle = thread::spawn(move || {
            for byte in wire {
                if theirs.write_all(&[byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
        });

        let started = Instant::now();
        let deadline = started + Duration::from_millis(150);
        let mut frames = 0;
        let err = loop {
            match read_frame_until(&ours, deadline) {
                Ok(Some(_)) => frames += 1,
                Ok(None) => panic!("the peer has not hung up"),
                Err(e) => break e,
            }
        };
        let elapsed = started.elapsed();

        assert!(timed_out(&err), "{err}");
        assert!(frames < 3, "read {frames} frames past the deadline");
        assert!(elapsed < Duration::from_millis(400), "took {elapsed:?}");
        drop(ours);
        trickle.join().unwrap();
    }

    #[test]
    fn agent_text_is_cut_and_cleaned_before_it_is_shown() {
        let hostile = format!("\x1b[2Jmount failed\n{}", "x".repeat(10_000));
        let shown = printable(&hostile);
        assert!(shown.starts_with("[2Jmount failed"));
        assert_eq!(shown.chars().count(), 300);
        assert!(!shown.chars().any(char::is_control));
    }

    #[test]
    fn a_peer_that_stops_reading_cannot_block_a_write() {
        // Nobody reads the other end, so the socket fills partway through a
        // large frame.
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let frame = Frame::on(
            1,
            Body::ExecStart(ExecStart {
                argv: vec!["x".repeat(900 * 1024)],
                env: Vec::new(),
                cwd: String::new(),
            }),
        );

        let started = Instant::now();
        let err =
            write_frame_until(&ours, started + Duration::from_millis(100), &frame).unwrap_err();
        let elapsed = started.elapsed();

        assert!(timed_out(&err), "{err}");
        assert!(
            elapsed >= Duration::from_millis(100),
            "gave up early: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    }

    #[test]
    fn a_silent_peer_times_out() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let started = Instant::now();
        let err = read_frame_until(&ours, started + Duration::from_millis(50)).unwrap_err();
        assert!(timed_out(&err), "{err}");
        assert!(started.elapsed() >= Duration::from_millis(50));
    }
}
