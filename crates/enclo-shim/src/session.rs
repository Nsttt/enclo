//! The shim's side of the agent link: wait for the guest to dial in and
//! configure it. Once the agent is ready, the link goes to the multiplexer in
//! `mux.rs`, which runs the commands and the power-off over it.
//!
//! This file also holds what both sides of that split need: the [`Link`],
//! which reads and writes one frame at a time against a deadline, and the
//! [`Sink`], which keeps a command's output within its limit.
//!
//! The session runs in the supervisor, and the VM is another process. So
//! something can happen while the shim waits for the agent that the agent
//! does not announce: the VM process ends. That is a [`Flag`] that the waits
//! here watch beside the socket.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use enclo_proto::{
    Body, Configure, Frame, Hello, MAX_FRAME_LEN, Network, PROTOCOL_VERSION, Ready, RootMount,
    capability, read_frame, write_frame,
};

use crate::spec::{ExecSpec, Spec};

/// When each stage of the boot was reached, on the host's clock.
#[derive(Debug)]
pub struct BootMarks {
    pub agent_connected: Instant,
    pub hello: Instant,
    pub ready: Instant,
}

/// How one command ended. The report spells these out, so a reader never has
/// to guess from an exit code what happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The command ran and returned an exit code.
    Exited,
    /// A signal ended the command.
    Signaled,
    /// The command was still running when its time was up.
    TimedOut,
    /// The run stopped before this command's turn.
    NotRun,
}

impl Outcome {
    /// The name the report uses.
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Exited => "exited",
            Outcome::Signaled => "signaled",
            Outcome::TimedOut => "timed_out",
            Outcome::NotRun => "not_run",
        }
    }
}

/// The most of one argument that the report or a message repeats.
const ARG_SHOWN_BYTES: usize = 256;

/// A command's arguments as the report and the messages show them: whole,
/// except that a long one is cut to its start and its length.
///
/// The `enclo` command writes a file into a sandbox by passing its content
/// as arguments, megabytes of it. A report that repeated them would be far
/// larger than everything else it says, and so would a line in the log.
pub fn shown_argv(argv: &[String]) -> Vec<String> {
    argv.iter()
        .map(|arg| {
            if arg.len() <= ARG_SHOWN_BYTES {
                return arg.clone();
            }
            let mut end = ARG_SHOWN_BYTES;
            while !arg.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}... [{} bytes in all]", &arg[..end], arg.len())
        })
        .collect()
}

#[derive(Debug)]
pub struct ExecResult {
    /// The command, as [`shown_argv`] gives it.
    pub argv: Vec<String>,
    pub outcome: Outcome,
    /// The exit code, or 128 plus the signal number for a command a signal
    /// ended. `None` when the command timed out or never ran.
    pub code: Option<i32>,
    pub signal: i32,
    pub guest_duration: Duration,
    pub host_duration: Duration,
    /// What the command wrote, whether or not all of it was kept.
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    /// Whether the output limit cut the stream.
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl ExecResult {
    /// The entry for a command the run never reached.
    pub fn not_run(exec: &ExecSpec) -> ExecResult {
        ExecResult {
            argv: shown_argv(&exec.argv),
            outcome: Outcome::NotRun,
            code: None,
            signal: 0,
            guest_duration: Duration::ZERO,
            host_duration: Duration::ZERO,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    pub fn succeeded(&self) -> bool {
        self.outcome == Outcome::Exited && self.code == Some(0)
    }
}

/// Where one of a command's output streams goes.
pub enum Target {
    Stdout,
    Stderr,
    File(File),
    /// Nowhere, because the file could not be opened.
    Nowhere,
}

/// One output stream of one command, with the output limit applied.
///
/// The guest decides how much a command prints. With a limit set, the shim
/// keeps that many bytes and only counts the rest, so neither the file nor
/// this process grows with what the guest sends.
///
/// A stream the host cannot write, because its volume is full for instance,
/// is treated the same way: the shim stops writing it, keeps counting, and
/// the report says the stream was cut. Ending the run there would end the VM
/// with its disk mounted, which costs the guest its latest writes for the
/// sake of output nobody can store anyway.
pub struct Sink {
    target: Target,
    /// What the stream is called in a message.
    name: String,
    limit: Option<u64>,
    /// Every byte the command wrote to this stream, kept or not.
    seen: u64,
    /// Whether bytes the limit allowed were dropped because of an error.
    lost: bool,
}

/// Opens an output file for appending, creating it for its owner only.
/// Append, so the commands of one spec can share a file. The mode is for a
/// file this call creates: command output can hold secrets.
fn open_output(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

/// Checks, before the guest boots, that every output file the spec names can
/// be opened. A path that is wrong is then an error with nothing started,
/// and not a run whose output goes nowhere.
pub fn check_output_files(spec: &Spec) -> Result<()> {
    for exec in &spec.exec {
        for path in [&exec.stdout_file, &exec.stderr_file].into_iter().flatten() {
            open_output(path)
                .with_context(|| format!("opening the output file {}", path.display()))?;
        }
    }
    Ok(())
}

impl Sink {
    /// Opens the stream's file, or falls back to the shim's own stream when
    /// the spec names none. A file that cannot be opened now, after
    /// [`check_output_files`] could, makes a sink that only counts.
    pub fn open(file: Option<&Path>, fallback: Target, limit: Option<u64>) -> Sink {
        let (target, name) = match file {
            Some(path) => {
                let name = path.display().to_string();
                match open_output(path) {
                    Ok(file) => (Target::File(file), name),
                    Err(err) => {
                        say!(
                            "enclo-shim: the output file {name} cannot be opened, so what the \
                             command writes there is dropped: {err}"
                        );
                        (Target::Nowhere, name)
                    }
                }
            }
            None => {
                let name = match fallback {
                    Target::Stderr => "stderr",
                    _ => "stdout",
                };
                (fallback, name.to_owned())
            }
        };
        Sink {
            target,
            name,
            limit,
            seen: 0,
            lost: false,
        }
    }

    /// Takes one chunk, keeps what the limit still allows, and writes it out
    /// at once so a reader following the file sees it as it arrives.
    pub fn write(&mut self, data: &[u8]) {
        let room = match self.limit {
            Some(limit) => limit.saturating_sub(self.seen),
            None => u64::MAX,
        };
        self.seen += data.len() as u64;
        let keep = &data[..(data.len() as u64).min(room) as usize];
        if keep.is_empty() {
            return;
        }
        let written = match &mut self.target {
            Target::Stdout => {
                let mut out = io::stdout().lock();
                out.write_all(keep).and_then(|()| out.flush())
            }
            Target::Stderr => {
                let mut err = io::stderr().lock();
                err.write_all(keep).and_then(|()| err.flush())
            }
            // A `File` has no buffer of its own, so there is nothing to flush.
            Target::File(file) => file.write_all(keep),
            Target::Nowhere => {
                self.lost = true;
                return;
            }
        };
        if let Err(err) = written {
            // Said once. From here on the stream is only counted.
            say!(
                "enclo-shim: writing {} failed, so the rest of that stream is dropped: {err}",
                self.name
            );
            self.target = Target::Nowhere;
            self.lost = true;
        }
    }

    /// Whether the stream as kept is missing part of what the command wrote.
    pub fn truncated(&self) -> bool {
        self.lost || self.limit.is_some_and(|limit| self.seen > limit)
    }

    /// Every byte the command wrote to this stream, kept or not.
    pub fn seen(&self) -> u64 {
        self.seen
    }

    /// A sink that keeps nothing, for a test that looks elsewhere.
    #[cfg(test)]
    pub fn nowhere() -> Sink {
        Sink {
            target: Target::Nowhere,
            name: "nowhere".to_owned(),
            limit: Some(0),
            seen: 0,
            lost: false,
        }
    }
}

/// What an agent must offer beyond `exec` for this shim to use it: commands
/// it can signal, and a power-off that says whether the disk was unmounted.
/// An agent without them is the one from 0.1.0.
const REQUIRED_CAPABILITIES: [&str; 3] = [
    capability::EXEC_MULTI,
    capability::EXEC_SIGNAL,
    capability::POWEROFF_GRACE,
];

/// An agent that has said it is ready, and the link to it.
pub struct Session {
    pub link: Link,
    pub marks: BootMarks,
    pub hello: Hello,
    pub ready: Ready,
}

/// A pipe whose two ends are closed by an exec. A descriptor is passed to
/// a child on purpose or not at all.
pub fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is the two-entry array `pipe` fills in.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just created and belong to nobody else.
    let ends = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for end in [&ends.0, &ends.1] {
        // macOS has no call that makes a pipe with the flag already set.
        // SAFETY: fcntl on a descriptor this function owns, with no pointers.
        if unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(ends)
}

/// Something that happened once and that a thread blocked in `poll` has to
/// hear of: the VM process ended, or the run was asked to stop.
///
/// It is a pipe that gets one byte when the flag is raised and is never
/// read, so its read end is readable from then on. A condition variable
/// would not do, because the waiting thread waits for a socket at the same
/// time.
pub struct Flag {
    raised: AtomicBool,
    read: OwnedFd,
    write: OwnedFd,
}

impl Flag {
    pub fn new() -> io::Result<Flag> {
        let (read, write) = pipe()?;
        Ok(Flag {
            raised: AtomicBool::new(false),
            read,
            write,
        })
    }

    /// Raises the flag. It stays raised.
    pub fn raise(&self) {
        if self.raised.swap(true, Ordering::SeqCst) {
            return;
        }
        loop {
            // One byte into an empty pipe: it cannot block or be cut short.
            // SAFETY: the buffer is one valid byte and the count says so.
            let rc = unsafe { libc::write(self.write.as_raw_fd(), b"!".as_ptr().cast(), 1) };
            if rc != -1 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return;
            }
        }
    }

    pub fn is_raised(&self) -> bool {
        self.raised.load(Ordering::SeqCst)
    }
}

/// Why a wait for the agent's socket ended without the socket: the VM
/// process ended, and nothing more will come from the agent.
#[derive(Debug)]
pub struct VmGone;

impl fmt::Display for VmGone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the VM process ended")
    }
}

impl std::error::Error for VmGone {}

impl From<VmGone> for io::Error {
    fn from(gone: VmGone) -> io::Error {
        io::Error::other(gone)
    }
}

fn vm_gone(err: &io::Error) -> bool {
    err.get_ref().is_some_and(|inner| inner.is::<VmGone>())
}

/// The agent closed the connection where the protocol has more to say.
#[derive(Debug)]
pub struct HungUp(pub String);

impl fmt::Display for HungUp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the agent hung up {}", self.0)
    }
}

impl std::error::Error for HungUp {}

/// Whether a session's error says that the guest's side went away under
/// it: the agent hung up, the connection broke, or the VM process ended.
///
/// The supervisor asks this to tell a guest that stopped by itself from a
/// run the supervisor gave up on. An error of the second kind, a timeout or
/// a frame that has no place, leaves the guest running.
pub fn went_away(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if cause.is::<HungUp>() {
            return true;
        }
        let Some(io) = cause.downcast_ref::<io::Error>() else {
            return false;
        };
        match io.kind() {
            _ if vm_gone(io) => true,
            // The end of the stream inside a frame.
            io::ErrorKind::UnexpectedEof => true,
            // From the kernel, and not the refusal `Link::write` makes up
            // after a frame that went out in part.
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => {
                io.raw_os_error().is_some()
            }
            _ => false,
        }
    })
}

/// What a wait for a descriptor ended with.
enum Waited {
    /// The descriptor is ready. A peer that hung up counts: the read or
    /// write that follows says what happened.
    Ready,
    /// The deadline passed.
    Late,
    /// The flag was raised, and the descriptor had nothing.
    Raised,
}

/// Blocks until `fd` is ready for `events`, which is `POLLIN` or `POLLOUT`,
/// `flag` is raised, or the deadline passes.
///
/// The descriptor is looked at first. Whatever the agent sent before the VM
/// ended is still in the socket, and a caller that was told of the flag
/// first would never read it.
fn wait_ready(
    fd: RawFd,
    events: libc::c_short,
    deadline: Instant,
    flag: Option<&Flag>,
) -> io::Result<Waited> {
    let entry = |fd, events| libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut fds = [entry(fd, events); 2];
        let mut count = 1;
        if let Some(flag) = flag {
            fds[1] = entry(flag.read.as_raw_fd(), libc::POLLIN);
            count = 2;
        }
        // Round up so a sub-millisecond remainder does not spin.
        let millis = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        // SAFETY: the first `count` entries are valid and the count says so.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, millis) };
        if rc > 0 {
            if fds[0].revents != 0 {
                return Ok(Waited::Ready);
            }
            if count == 2 && fds[1].revents != 0 {
                return Ok(Waited::Raised);
            }
            continue;
        }
        if rc == 0 {
            if left.is_zero() {
                return Ok(Waited::Late);
            }
            continue;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// How much is asked of the socket in one read. A frame of command output
/// is at most a little more than this.
const READ_CHUNK: usize = 64 * 1024;

/// The connection to the agent, read and written one frame at a time, each
/// with a deadline.
///
/// Moving one frame takes several `read` or `write` calls. If each call
/// had a timeout of its own, a guest that sent one byte just before every
/// timeout, or took one, would keep the shim waiting for as long as it
/// liked. So the socket never blocks, and every wait for it counts against
/// the one deadline of the frame.
///
/// A deadline can pass in the middle of a frame, and the session goes on
/// after some of them: a command's time is up while it is printing, and the
/// shim still has to end it and power the guest off. So what has arrived of
/// a frame stays in `held`, and the next read carries on from there. A
/// reader that dropped those bytes would take the middle of the frame for
/// the start of the next one.
///
/// Every wait also watches for the end of the VM process, when the link was
/// told how. The agent's socket is libkrun's, so it closes when that process
/// ends, but only the flag says so at once and for certain.
pub struct Link {
    pub(crate) stream: UnixStream,
    /// What arrived and was not handed out yet: the rest of `held` from
    /// `at` on. It is never more than one frame and one read.
    held: Vec<u8>,
    at: usize,
    /// Set when a frame went out in part. The agent is then waiting for the
    /// rest of it, and would read anything sent later as that rest.
    pub(crate) cut: bool,
    /// Raised when the VM process has ended.
    gone: Option<Arc<Flag>>,
    /// When the agent dialled in.
    connected: Instant,
}

impl Link {
    pub fn new(stream: UnixStream) -> io::Result<Link> {
        // The waiting is done by `wait_ready`, with the deadline. A socket
        // timeout would do it too, but macOS refuses to set one on a socket
        // whose peer has hung up, and a hangup would then be reported as an
        // invalid argument.
        stream.set_nonblocking(true)?;
        Ok(Link {
            stream,
            held: Vec::new(),
            at: 0,
            cut: false,
            gone: None,
            connected: Instant::now(),
        })
    }

    /// Takes one whole frame out of what has arrived, if there is one.
    fn whole(&mut self) -> io::Result<Option<Frame>> {
        let waiting = &self.held[self.at..];
        let Some((prefix, rest)) = waiting.split_first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*prefix) as usize;
        // Checked as soon as the length is known, before any of the frame
        // is waited for or stored.
        if len > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("peer announced a {len} byte frame, limit is {MAX_FRAME_LEN}"),
            ));
        }
        if rest.len() < len {
            return Ok(None);
        }
        // The protocol's own reader decodes it, from bytes that are all
        // here, so it cannot stop halfway.
        let mut whole = &waiting[..4 + len];
        let frame = read_frame(&mut whole)?;
        self.at += 4 + len;
        if self.at == self.held.len() {
            self.held.clear();
            self.at = 0;
        }
        Ok(frame)
    }

    /// Two links over the one connection: the first is only ever read and
    /// the second only ever written, each by a thread of its own. What has
    /// arrived of a frame stays with the first.
    pub fn split(self) -> io::Result<(Link, Link)> {
        let writer = Link {
            stream: self.stream.try_clone()?,
            held: Vec::new(),
            at: 0,
            cut: self.cut,
            gone: self.gone.clone(),
            connected: self.connected,
        };
        Ok((self, writer))
    }

    /// Reads one frame, giving up at `deadline` however the bytes arrive.
    /// `Ok(None)` means the agent closed the connection between frames.
    ///
    /// When the deadline passes, the error is `TimedOut` and nothing is
    /// lost: a later call returns the frame that was on its way.
    pub fn read(&mut self, deadline: Instant) -> io::Result<Option<Frame>> {
        loop {
            if let Some(frame) = self.whole()? {
                return Ok(Some(frame));
            }
            // Looked at before every read, so an agent that never stops
            // sending cannot keep the shim past the deadline either.
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // What was handed out is dropped here, so `held` stays as small
            // as its comment says.
            self.held.drain(..self.at);
            self.at = 0;
            let filled = self.held.len();
            self.held.resize(filled + READ_CHUNK, 0);
            let read = self.stream.read(&mut self.held[filled..]);
            self.held.truncate(filled + *read.as_ref().unwrap_or(&0));
            match read {
                Ok(0) if filled == 0 => return Ok(None),
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let gone = self.gone.as_deref();
                    match wait_ready(self.stream.as_raw_fd(), libc::POLLIN, deadline, gone)? {
                        Waited::Ready => {}
                        Waited::Late => return Err(io::ErrorKind::TimedOut.into()),
                        Waited::Raised => return Err(VmGone.into()),
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Writes one frame, giving up at `deadline`. An agent that stops
    /// reading fills the socket, and a plain write would then block for
    /// good.
    ///
    /// A frame that went out only in part leaves the agent in the middle of
    /// it. Nothing more is sent after that: every later write fails at once.
    pub fn write(&mut self, deadline: Instant, frame: &Frame) -> io::Result<()> {
        if self.cut {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "an earlier frame reached the agent only in part, so it cannot read another",
            ));
        }
        let mut wire = Vec::new();
        write_frame(&mut wire, frame)?;
        let mut sent = 0;
        let failed = loop {
            if sent == wire.len() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                break io::ErrorKind::TimedOut.into();
            }
            match self.stream.write(&wire[sent..]) {
                Ok(0) => break io::ErrorKind::WriteZero.into(),
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let gone = self.gone.as_deref();
                    match wait_ready(self.stream.as_raw_fd(), libc::POLLOUT, deadline, gone) {
                        Ok(Waited::Ready) => {}
                        Ok(Waited::Late) => break io::ErrorKind::TimedOut.into(),
                        Ok(Waited::Raised) => break VmGone.into(),
                        Err(e) => break e,
                    }
                }
                Err(e) => break e,
            }
        };
        self.cut = sent > 0;
        Err(failed)
    }
}

/// Names a frame for an error message without printing what is in it. The
/// agent chooses the contents, and a frame can be a megabyte.
pub fn kind(frame: &Frame) -> &'static str {
    match &frame.body {
        Some(Body::Hello(_)) => "hello",
        Some(Body::Configure(_)) => "configure",
        Some(Body::Ready(_)) => "ready",
        Some(Body::Error(_)) => "error",
        Some(Body::ExecStart(_)) => "exec start",
        Some(Body::ExecOutput(_)) => "exec output",
        Some(Body::ExecExit(_)) => "exec exit",
        Some(Body::ExecSignal(_)) => "exec signal",
        Some(Body::ExecStdin(_)) => "exec stdin",
        Some(Body::ExecWindow(_)) => "exec window",
        Some(Body::Poweroff(_)) => "poweroff",
        Some(Body::Bye(_)) => "bye",
        Some(Body::FsFreeze(_)) => "fs freeze",
        Some(Body::FsThaw(_)) => "fs thaw",
        Some(Body::FsState(_)) => "fs state",
        Some(Body::Clock(_)) => "clock",
        None => "an empty frame",
    }
}

/// Text from the agent, cut down to something safe to put in an error
/// message: no control characters, and not much of it.
pub fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(300).collect()
}

pub fn timed_out(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::TimedOut
}

/// The one deadline of a boot, and what else the boot watches.
pub struct Boot {
    deadline: Instant,
    /// What the deadline was counted from, for the messages.
    patience: Duration,
    /// Raised when the VM process has ended.
    gone: Option<Arc<Flag>>,
}

impl Boot {
    /// A boot that has `patience` from now. `gone` ends it at once, with
    /// an error. A request to stop does not: a guest that is half way up
    /// has its disk mounted, and the way to unmount it is to finish the
    /// boot and power off.
    pub fn new(patience: Duration, gone: Option<Arc<Flag>>) -> Boot {
        Boot {
            deadline: Instant::now() + patience,
            patience,
            gone,
        }
    }

    fn secs(&self) -> f64 {
        self.patience.as_secs_f64()
    }
}

impl Session {
    /// Waits for the agent to dial in.
    ///
    /// This is a step of its own because of what a failure means. Before
    /// it, the guest has not shown that it runs. After it, the guest is up
    /// and may have the disk mounted, so it is worth waiting for.
    pub fn accept(listener: &UnixListener, boot: &Boot) -> Result<Link> {
        match wait_ready(
            listener.as_raw_fd(),
            libc::POLLIN,
            boot.deadline,
            boot.gone.as_deref(),
        )? {
            Waited::Ready => {}
            Waited::Late => bail!("the agent did not connect within {}s", boot.secs()),
            Waited::Raised => {
                return Err(io::Error::from(VmGone)).context("waiting for the agent");
            }
        }
        let (stream, _) = listener.accept().context("accepting the agent")?;
        let mut link = Link::new(stream).context("setting up the agent's connection")?;
        link.gone.clone_from(&boot.gone);
        Ok(link)
    }

    /// Takes an agent that has dialled in from hello to ready.
    pub fn greet(mut link: Link, spec: &Spec, boot: &Boot) -> Result<Session> {
        let deadline = boot.deadline;
        let agent_connected = link.connected;

        let late = || anyhow!("the agent did not become ready within {}s", boot.secs());

        let hello = match link.read(deadline) {
            Ok(Some(Frame {
                body: Some(Body::Hello(hello)),
                ..
            })) => hello,
            Ok(Some(other)) => bail!("expected hello, got {}", kind(&other)),
            Ok(None) => return Err(HungUp("before its hello".to_owned()).into()),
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
        // Refused here, before configure, so an agent this shim cannot end
        // cleanly never gets to mount the writable disk.
        for needed in REQUIRED_CAPABILITIES {
            if !hello.capabilities.iter().any(|c| c == needed) {
                bail!(
                    "the guest image is older than this enclo-shim: it lacks {needed}. \
                     Reinstall enclo, or run `make guest`"
                );
            }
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
        match link.write(deadline, &Frame::control(Body::Configure(configure))) {
            Ok(()) => {}
            Err(e) if timed_out(&e) => return Err(late()),
            Err(e) => return Err(e).context("sending configure"),
        }

        let ready = match link.read(deadline) {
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
            Ok(None) => return Err(HungUp("before it was ready".to_owned()).into()),
            Err(e) if timed_out(&e) => return Err(late()),
            Err(e) => return Err(e).context("waiting for the agent to be ready"),
        };
        let ready_at = Instant::now();

        Ok(Session {
            link,
            marks: BootMarks {
                agent_connected,
                hello: hello_at,
                ready: ready_at,
            },
            hello,
            ready,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use enclo_proto::{Bye, ExecStart, write_frame};

    use super::*;

    fn bye_bytes() -> Vec<u8> {
        let mut wire = Vec::new();
        write_frame(&mut wire, &Frame::control(Body::Bye(Bye::default()))).unwrap();
        wire
    }

    #[test]
    fn a_whole_frame_arrives_before_the_deadline() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut link = Link::new(ours).unwrap();
        theirs.write_all(&bye_bytes()).unwrap();
        let frame = link.read(Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(frame, Some(Frame::control(Body::Bye(Bye::default()))));
    }

    #[test]
    fn a_deadline_inside_a_frame_loses_none_of_it() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut link = Link::new(ours).unwrap();
        let mut wire = Vec::new();
        write_frame(&mut wire, &output(1, b"cut in two")).unwrap();

        // The length and a little of the body, and then the deadline. A
        // reader that forgot these bytes would read the rest of the body as
        // a length, and the session would be over.
        for cut in [2, 6, wire.len() - 1] {
            theirs.write_all(&wire[..cut]).unwrap();
            let err = link
                .read(Instant::now() + Duration::from_millis(30))
                .unwrap_err();
            assert!(timed_out(&err), "{err}");
            // The rest arrives with the next frame right behind it, and
            // both come out whole and in order.
            theirs.write_all(&wire[cut..]).unwrap();
            theirs.write_all(&bye_bytes()).unwrap();
            let patience = Instant::now() + Duration::from_secs(5);
            assert_eq!(link.read(patience).unwrap(), Some(output(1, b"cut in two")));
            assert_eq!(
                link.read(patience).unwrap(),
                Some(Frame::control(Body::Bye(Bye::default())))
            );
        }

        // A hangup between frames is the end, and one inside a frame is an
        // error, as it is for the protocol's own reader.
        theirs.write_all(&wire[..5]).unwrap();
        drop(theirs);
        let err = link
            .read(Instant::now() + Duration::from_secs(5))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        let mut link = Link::new(ours).unwrap();
        assert_eq!(
            link.read(Instant::now() + Duration::from_secs(5)).unwrap(),
            None
        );
    }

    #[test]
    fn a_frame_larger_than_the_limit_is_refused_at_its_length() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut link = Link::new(ours).unwrap();
        theirs
            .write_all(&((MAX_FRAME_LEN + 1) as u32).to_be_bytes())
            .unwrap();
        // Refused on the four bytes alone: the megabyte is never waited for.
        let started = Instant::now();
        let err = link.read(started + Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_trickling_peer_cannot_outlast_the_deadline() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut link = Link::new(ours).unwrap();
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
            match link.read(deadline) {
                Ok(Some(_)) => frames += 1,
                Ok(None) => panic!("the peer has not hung up"),
                Err(e) => break e,
            }
        };
        let elapsed = started.elapsed();

        assert!(timed_out(&err), "{err}");
        assert!(frames < 3, "read {frames} frames past the deadline");
        assert!(elapsed < Duration::from_millis(400), "took {elapsed:?}");
        drop(link);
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
    fn long_arguments_are_cut_short_where_they_are_repeated() {
        let argv = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "x".repeat(ARG_SHOWN_BYTES),
            "y".repeat(ARG_SHOWN_BYTES + 1),
            // A cut that would land inside a character moves back to its start.
            format!(
                "{}\u{65e5}{}",
                "z".repeat(ARG_SHOWN_BYTES - 1),
                "z".repeat(5000)
            ),
        ];
        let shown = shown_argv(&argv);
        assert_eq!(shown[..3], argv[..3]);
        assert_eq!(
            shown[3],
            format!("{}... [257 bytes in all]", "y".repeat(ARG_SHOWN_BYTES))
        );
        assert_eq!(
            shown[4],
            format!("{}... [5258 bytes in all]", "z".repeat(ARG_SHOWN_BYTES - 1))
        );
        // What a result carries is the short form, so a report of a command
        // with megabytes of arguments stays small.
        let exec = ExecSpec {
            argv: vec!["sh".to_owned(), "a".repeat(100_000)],
            env: Vec::new(),
            cwd: String::new(),
            timeout_secs: 1,
            stdout_file: None,
            stderr_file: None,
        };
        let result = ExecResult::not_run(&exec);
        assert!(result.argv[1].len() < 300, "{}", result.argv[1].len());
    }

    #[test]
    fn a_peer_that_stops_reading_cannot_block_a_write() {
        // Nobody reads the other end, so the socket fills partway through a
        // large frame.
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let mut link = Link::new(ours).unwrap();
        let frame = Frame::on(
            1,
            Body::ExecStart(ExecStart {
                argv: vec!["x".repeat(900 * 1024)],
                ..ExecStart::default()
            }),
        );

        let started = Instant::now();
        let err = link
            .write(started + Duration::from_millis(100), &frame)
            .unwrap_err();
        let elapsed = started.elapsed();

        assert!(timed_out(&err), "{err}");
        assert!(
            elapsed >= Duration::from_millis(100),
            "gave up early: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");

        // Part of the frame went out, so the peer is in the middle of it.
        // A frame sent now would be read as the rest of that one, so none
        // is sent, and the refusal does not wait for the deadline.
        assert!(link.cut);
        let started = Instant::now();
        let err = link
            .write(started + Duration::from_secs(5), &exit(0, 0))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_frame_that_never_started_leaves_the_link_usable() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut link = Link::new(ours).unwrap();
        // The deadline is already over, so not one byte goes out.
        let err = link.write(Instant::now(), &exit(0, 0)).unwrap_err();
        assert!(timed_out(&err), "{err}");
        assert!(!link.cut);
        link.write(Instant::now() + Duration::from_secs(5), &exit(3, 0))
            .unwrap();
        assert_eq!(read_frame(&mut theirs).unwrap(), Some(exit(3, 0)));
    }

    fn temp_path(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("enclo-sink-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn output_past_the_limit_is_counted_and_not_written() {
        let path = temp_path("cap");
        let mut sink = Sink::open(Some(&path), Target::Stdout, Some(10));
        sink.write(b"123456");
        assert!(!sink.truncated());
        // This chunk straddles the limit: four bytes fit and two do not.
        sink.write(b"abcdef");
        sink.write(b"dropped");
        assert!(sink.truncated());
        assert_eq!(sink.seen, 19);
        assert_eq!(std::fs::read(&path).unwrap(), b"123456abcd");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn output_that_ends_exactly_at_the_limit_is_not_called_cut() {
        let path = temp_path("exact");
        let mut sink = Sink::open(Some(&path), Target::Stdout, Some(4));
        sink.write(b"1234");
        assert!(!sink.truncated());
        assert_eq!(std::fs::read(&path).unwrap(), b"1234");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_output_file_is_private_and_shared_by_appending() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_path("append");
        let mut first = Sink::open(Some(&path), Target::Stdout, None);
        first.write(b"one\n");
        // A second command of the same spec opens the same file.
        let mut second = Sink::open(Some(&path), Target::Stdout, None);
        second.write(b"two\n");
        assert!(!second.truncated());
        assert_eq!(std::fs::read(&path).unwrap(), b"one\ntwo\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_stream_the_host_cannot_write_is_counted_and_reported_as_cut() {
        // A descriptor that refuses every write, as a file on a full volume
        // does: this one is open for reading only.
        let path = temp_path("unwritable");
        std::fs::write(&path, b"").unwrap();
        let mut sink = Sink {
            target: Target::File(File::open(&path).unwrap()),
            name: "the test file".to_owned(),
            limit: Some(1000),
            seen: 0,
            lost: false,
        };
        sink.write(b"first");
        assert!(sink.truncated());
        // Later chunks are counted and nothing is tried again.
        sink.write(b"second");
        assert_eq!(sink.seen, 11);
        assert!(matches!(sink.target, Target::Nowhere));
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        std::fs::remove_file(path).unwrap();

        // A file that cannot be opened at all: nothing was lost until the
        // command writes something.
        let missing = Path::new("/nonexistent-enclo-dir/stdout");
        let mut sink = Sink::open(Some(missing), Target::Stdout, None);
        assert!(!sink.truncated());
        sink.write(b"");
        assert!(!sink.truncated());
        sink.write(b"x");
        assert!(sink.truncated());
        assert_eq!(sink.seen, 1);
    }

    #[test]
    fn output_files_that_cannot_be_opened_are_found_before_the_boot() {
        let dir = std::env::temp_dir().join(format!("enclo-sink-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for image in ["system", "root", "disk"] {
            std::fs::write(dir.join(image), b"").unwrap();
        }
        let write_spec = |stdout: &str| {
            let text = format!(
                r#"{{ "system_image": "system", "root_image": "root", "writable_disk": "disk",
                     "exec": [{{ "argv": ["true"], "stdout_file": "{stdout}" }}] }}"#
            );
            std::fs::write(dir.join("spec.json"), text).unwrap();
            Spec::load(&dir.join("spec.json")).unwrap()
        };
        assert!(check_output_files(&write_spec("out")).is_ok());
        assert!(dir.join("out").is_file());
        let err = check_output_files(&write_spec("no-such-dir/out")).unwrap_err();
        assert!(format!("{err:#}").contains("no-such-dir/out"), "{err:#}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn exit(code: i32, signal: i32) -> Frame {
        Frame::on(
            1,
            Body::ExecExit(enclo_proto::ExecExit {
                code,
                signal,
                duration_ns: 1_000_000,
            }),
        )
    }

    fn output(fd: u32, data: &[u8]) -> Frame {
        Frame::on(
            1,
            Body::ExecOutput(enclo_proto::ExecOutput {
                fd,
                data: data.to_vec(),
            }),
        )
    }

    /// A spec for a handshake that is over in milliseconds.
    fn boot_spec(name: &str) -> (Spec, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("enclo-hs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for image in ["system", "root", "disk"] {
            std::fs::write(dir.join(image), b"").unwrap();
        }
        let text = r#"{ "system_image": "system", "root_image": "root", "writable_disk": "disk",
                        "exec": [{ "argv": ["true"] }] }"#;
        std::fs::write(dir.join("spec.json"), text).unwrap();
        (Spec::load(&dir.join("spec.json")).unwrap(), dir)
    }

    /// Plays an agent that says hello with `capabilities` and then reports
    /// every frame the shim sends it until the shim hangs up.
    fn establish_with(name: &str, capabilities: &[&str]) -> (Result<Session>, Vec<Frame>) {
        let (spec, dir) = boot_spec(name);
        // The directory's own path can be longer than a socket's may be.
        let socket =
            std::path::PathBuf::from(format!("/tmp/enclo-hs-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let hello = Frame::control(Body::Hello(Hello {
            protocol: PROTOCOL_VERSION,
            capabilities: capabilities.iter().map(|&c| c.to_owned()).collect(),
            agent_version: "0.1.0".to_owned(),
            agent_start_boot_ns: 0,
            hello_boot_ns: 0,
        }));
        let agent = {
            let socket = socket.clone();
            thread::spawn(move || {
                let mut stream = UnixStream::connect(socket).unwrap();
                write_frame(&mut stream, &hello).unwrap();
                let mut sent = Vec::new();
                while let Ok(Some(frame)) = read_frame(&mut stream) {
                    let configure = matches!(frame.body, Some(Body::Configure(_)));
                    sent.push(frame);
                    if configure {
                        let ready = Frame::control(Body::Ready(Ready::default()));
                        write_frame(&mut stream, &ready).unwrap();
                    }
                }
                sent
            })
        };
        let boot = Boot::new(Duration::from_secs(5), None);
        let session =
            Session::accept(&listener, &boot).and_then(|link| Session::greet(link, &spec, &boot));
        // The agent thread ends when the shim's end of the socket closes,
        // which for a session that was made is when it is dropped.
        let (session, sent) = match session {
            Ok(session) => {
                let stream = session.link.stream.try_clone().unwrap();
                stream.shutdown(std::net::Shutdown::Both).unwrap();
                (Ok(session), agent.join().unwrap())
            }
            Err(err) => (Err(err), agent.join().unwrap()),
        };
        std::fs::remove_file(socket).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        (session, sent)
    }

    #[test]
    fn an_agent_from_an_older_image_is_refused_before_it_is_configured() {
        // What the agent of 0.1.0 announces.
        let (session, sent) = establish_with("old", &[capability::EXEC]);
        let err = format!("{:#}", session.err().expect("an old agent was accepted"));
        assert!(
            err.contains("the guest image is older than this enclo-shim: it lacks exec.multi"),
            "{err}"
        );
        assert!(
            err.contains("Reinstall enclo, or run `make guest`"),
            "{err}"
        );
        // No configure went out, so the old agent mounted nothing.
        assert_eq!(sent, []);

        // One capability short is refused the same way, by its name.
        let (session, sent) = establish_with(
            "short",
            &[
                capability::EXEC,
                capability::EXEC_MULTI,
                capability::EXEC_SIGNAL,
            ],
        );
        let err = format!(
            "{:#}",
            session.err().expect("accepted without poweroff.grace")
        );
        assert!(err.contains("it lacks poweroff.grace"), "{err}");
        assert_eq!(sent, []);
    }

    #[test]
    fn an_agent_with_what_the_shim_needs_is_configured() {
        let (session, sent) = establish_with(
            "new",
            &[
                capability::EXEC,
                capability::EXEC_MULTI,
                capability::EXEC_SIGNAL,
                capability::EXEC_STDIN,
                capability::POWEROFF_GRACE,
                capability::FS_FREEZE,
                capability::CLOCK,
            ],
        );
        assert!(session.is_ok(), "{:#}", session.err().unwrap());
        assert!(matches!(
            sent.as_slice(),
            [Frame {
                body: Some(Body::Configure(_)),
                ..
            }]
        ));
    }

    #[test]
    fn a_silent_peer_times_out() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let mut link = Link::new(ours).unwrap();
        let started = Instant::now();
        let err = link.read(started + Duration::from_millis(50)).unwrap_err();
        assert!(timed_out(&err), "{err}");
        assert!(started.elapsed() >= Duration::from_millis(50));
    }
}
