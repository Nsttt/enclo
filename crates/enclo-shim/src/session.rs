//! The shim's side of the agent link: wait for the guest to dial in, configure
//! it, run the spec's commands, and ask it to power off.
//!
//! A command that runs out of time is ended inside the guest, with SIGTERM
//! and then SIGKILL to its process group, and the guest is powered off like
//! after any other command. The disk is unmounted either way.
//!
//! The session runs in the supervisor, and the VM is another process. Two
//! things can therefore happen while it waits for the agent that the agent
//! does not announce: the VM process ends, and the supervisor is told to
//! stop. Each is a [`Flag`] that the waits here watch beside the socket.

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
    Body, Bye, CONTROL_STREAM, Configure, ExecExit, ExecSignal, ExecStart, Frame, Hello,
    MAX_FRAME_LEN, Network, PROTOCOL_VERSION, Poweroff, Ready, RootMount, capability, read_frame,
    write_frame,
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
enum Target {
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
struct Sink {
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
    fn open(file: Option<&Path>, fallback: Target, limit: Option<u64>) -> Sink {
        let (target, name) = match file {
            Some(path) => {
                let name = path.display().to_string();
                match open_output(path) {
                    Ok(file) => (Target::File(file), name),
                    Err(err) => {
                        eprintln!(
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
    fn write(&mut self, data: &[u8]) {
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
            eprintln!(
                "enclo-shim: writing {} failed, so the rest of that stream is dropped: {err}",
                self.name
            );
            self.target = Target::Nowhere;
            self.lost = true;
        }
    }

    /// Whether the stream as kept is missing part of what the command wrote.
    fn truncated(&self) -> bool {
        self.lost || self.limit.is_some_and(|limit| self.seen > limit)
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

/// How long a command gets between SIGTERM and SIGKILL once its time is up,
/// and how long the shim then waits for the kill to show.
const KILL_GRACE: Duration = Duration::from_secs(5);

pub struct Session {
    link: Link,
    pub marks: BootMarks,
    pub hello: Hello,
    pub ready: Ready,
    kill_grace: Duration,
    /// Raised when the run is asked to end. Only a command that is running
    /// looks at it: see [`Session::exec`].
    stop: Option<Arc<Flag>>,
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

/// Why a wait for the agent's socket ended without the socket.
#[derive(Debug)]
enum Cut {
    /// The VM process ended. Nothing more will come from the agent.
    VmGone,
    /// The run was asked to stop while a command was running.
    Asked,
}

impl fmt::Display for Cut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Cut::VmGone => "the VM process ended",
            Cut::Asked => "the run was asked to stop",
        })
    }
}

impl std::error::Error for Cut {}

impl From<Cut> for io::Error {
    fn from(cut: Cut) -> io::Error {
        io::Error::other(cut)
    }
}

fn cut_of(err: &io::Error) -> Option<&Cut> {
    err.get_ref()?.downcast_ref()
}

/// The agent closed the connection where the protocol has more to say.
#[derive(Debug)]
struct HungUp(String);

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
            _ if matches!(cut_of(io), Some(Cut::VmGone)) => true,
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
    /// The flag at this place in the list was raised, and the descriptor
    /// had nothing.
    Raised(usize),
}

/// Blocks until `fd` is ready for `events`, which is `POLLIN` or `POLLOUT`,
/// one of `flags` is raised, or the deadline passes.
///
/// The descriptor is looked at first. Whatever the agent sent before the VM
/// ended is still in the socket, and a caller that was told of the flag
/// first would never read it.
fn wait_ready(
    fd: RawFd,
    events: libc::c_short,
    deadline: Instant,
    flags: [Option<&Flag>; 2],
) -> io::Result<Waited> {
    let entry = |fd, events| libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut fds = [entry(fd, events); 3];
        let mut places = [0usize; 3];
        let mut count = 1;
        for (place, flag) in flags.iter().enumerate() {
            if let Some(flag) = flag {
                fds[count] = entry(flag.read.as_raw_fd(), libc::POLLIN);
                places[count] = place;
                count += 1;
            }
        }
        // Round up so a sub-millisecond remainder does not spin.
        let millis = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        // SAFETY: the first `count` entries are valid and the count says so.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, millis) };
        if rc > 0 {
            if fds[0].revents != 0 {
                return Ok(Waited::Ready);
            }
            if let Some(at) = (1..count).find(|&at| fds[at].revents != 0) {
                return Ok(Waited::Raised(places[at]));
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
    stream: UnixStream,
    /// What arrived and was not handed out yet: the rest of `held` from
    /// `at` on. It is never more than one frame and one read.
    held: Vec<u8>,
    at: usize,
    /// Set when a frame went out in part. The agent is then waiting for the
    /// rest of it, and would read anything sent later as that rest.
    cut: bool,
    /// Raised when the VM process has ended.
    gone: Option<Arc<Flag>>,
    /// When the agent dialled in.
    connected: Instant,
}

impl Link {
    fn new(stream: UnixStream) -> io::Result<Link> {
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

    /// Reads one frame, giving up at `deadline` however the bytes arrive.
    /// `Ok(None)` means the agent closed the connection between frames.
    ///
    /// When the deadline passes, the error is `TimedOut` and nothing is
    /// lost: a later call returns the frame that was on its way.
    fn read(&mut self, deadline: Instant) -> io::Result<Option<Frame>> {
        self.read_or(deadline, None)
    }

    /// Like [`Link::read`], and gives up as well when `stop` is raised
    /// while there is nothing to read. Nothing is lost then either.
    fn read_or(&mut self, deadline: Instant, stop: Option<&Flag>) -> io::Result<Option<Frame>> {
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
                    let flags = [self.gone.as_deref(), stop];
                    match wait_ready(self.stream.as_raw_fd(), libc::POLLIN, deadline, flags)? {
                        Waited::Ready => {}
                        Waited::Late => return Err(io::ErrorKind::TimedOut.into()),
                        Waited::Raised(0) => return Err(Cut::VmGone.into()),
                        Waited::Raised(_) => return Err(Cut::Asked.into()),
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
    fn write(&mut self, deadline: Instant, frame: &Frame) -> io::Result<()> {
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
                    let flags = [self.gone.as_deref(), None];
                    match wait_ready(self.stream.as_raw_fd(), libc::POLLOUT, deadline, flags) {
                        Ok(Waited::Ready) => {}
                        Ok(Waited::Late) => break io::ErrorKind::TimedOut.into(),
                        Ok(Waited::Raised(_)) => break Cut::VmGone.into(),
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

fn timed_out(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::TimedOut
}

/// The one deadline of a boot, and what else the boot watches.
pub struct Boot {
    deadline: Instant,
    /// What the deadline was counted from, for the messages.
    patience: Duration,
    /// Raised when the VM process has ended.
    gone: Option<Arc<Flag>>,
    /// Raised when the run is asked to end.
    stop: Option<Arc<Flag>>,
}

impl Boot {
    /// A boot that has `patience` from now. `gone` ends it at once, with
    /// an error. `stop` does not: a guest that is half way up has its disk
    /// mounted, and the way to unmount it is to finish the boot and power
    /// off. The session keeps `stop` for the commands that follow.
    pub fn new(patience: Duration, gone: Option<Arc<Flag>>, stop: Option<Arc<Flag>>) -> Boot {
        Boot {
            deadline: Instant::now() + patience,
            patience,
            gone,
            stop,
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
        let flags = [boot.gone.as_deref(), None];
        match wait_ready(listener.as_raw_fd(), libc::POLLIN, boot.deadline, flags)? {
            Waited::Ready => {}
            Waited::Late => bail!("the agent did not connect within {}s", boot.secs()),
            Waited::Raised(_) => {
                return Err(io::Error::from(Cut::VmGone)).context("waiting for the agent");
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
            kill_grace: KILL_GRACE,
            stop: boot.stop.clone(),
        })
    }

    /// Runs one command and copies its output, as it arrives, to the files
    /// the spec names or to this process's stdout and stderr.
    ///
    /// A command that runs out of time is a result, not an error. Its
    /// process group is ended first, so the session can go on to power the
    /// guest off. See [`Session::end_command`].
    ///
    /// A run that is asked to stop while the command runs ends the command
    /// the same way, and that is a result too: what the signal made of it.
    pub fn exec(
        &mut self,
        stream_id: u32,
        exec: &ExecSpec,
        output_limit: Option<u64>,
    ) -> Result<ExecResult> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(exec.timeout_secs);
        let mut stdout = Sink::open(exec.stdout_file.as_deref(), Target::Stdout, output_limit);
        let mut stderr = Sink::open(exec.stderr_file.as_deref(), Target::Stderr, output_limit);
        let start = ExecStart {
            argv: exec.argv.clone(),
            env: exec.env.clone(),
            cwd: exec.cwd.clone(),
            stdin: false,
            helper: String::new(),
            out_window: 0,
        };
        let timeout = |stdout: &Sink, stderr: &Sink| ExecResult {
            argv: shown_argv(&exec.argv),
            outcome: Outcome::TimedOut,
            code: None,
            signal: 0,
            guest_duration: Duration::ZERO,
            host_duration: started.elapsed(),
            stdout_bytes: stdout.seen,
            stderr_bytes: stderr.seen,
            stdout_truncated: stdout.truncated(),
            stderr_truncated: stderr.truncated(),
        };
        match self
            .link
            .write(deadline, &Frame::on(stream_id, Body::ExecStart(start)))
        {
            Ok(()) => {}
            // The agent never took the whole frame, so there is no command
            // to end. If it took a part, the link refuses the power-off
            // that comes next, and the caller ends the VM as it is.
            Err(e) if timed_out(&e) => return Ok(timeout(&stdout, &stderr)),
            Err(e) => return Err(e).context("sending exec"),
        }

        let mut sinks = Sinks {
            stream_id,
            argv: &exec.argv,
            stdout: &mut stdout,
            stderr: &mut stderr,
        };
        loop {
            // Asked before every read as well as inside it. A command that
            // never stops printing always has a frame waiting, and the read
            // would not get as far as looking at the flag.
            let read = if self.stop.as_deref().is_some_and(Flag::is_raised) {
                Err(Cut::Asked.into())
            } else {
                self.link.read_or(deadline, self.stop.as_deref())
            };
            let exit = match read {
                Ok(frame) => sinks.take(frame)?,
                // The deadline may have passed with a frame half read. The
                // link keeps that half, and the reads that follow, to end
                // the command and to power off, carry on from it.
                Err(e) if timed_out(&e) => {
                    Self::end_command(&mut self.link, self.kill_grace, &mut sinks)?;
                    return Ok(timeout(&stdout, &stderr));
                }
                Err(e) if matches!(cut_of(&e), Some(Cut::Asked)) => {
                    // A command that outlives both signals is recorded as
                    // killed, which is what the power-off makes of it next.
                    Some(
                        Self::end_command(&mut self.link, self.kill_grace, &mut sinks)?.unwrap_or(
                            ExecExit {
                                code: 128 + libc::SIGKILL,
                                signal: libc::SIGKILL,
                                duration_ns: 0,
                            },
                        ),
                    )
                }
                Err(e) => return Err(e).context("reading from the agent"),
            };
            if let Some(exit) = exit {
                return Ok(ExecResult {
                    argv: shown_argv(&exec.argv),
                    outcome: if exit.signal != 0 {
                        Outcome::Signaled
                    } else {
                        Outcome::Exited
                    },
                    code: Some(exit.code),
                    signal: exit.signal,
                    guest_duration: Duration::from_nanos(exit.duration_ns),
                    host_duration: started.elapsed(),
                    stdout_bytes: stdout.seen,
                    stderr_bytes: stderr.seen,
                    stdout_truncated: stdout.truncated(),
                    stderr_truncated: stderr.truncated(),
                });
            }
        }
    }

    /// Ends a command whose time is up, or whose run was asked to stop:
    /// SIGTERM to its process group, then SIGKILL if it has not exited
    /// within the grace, then the same wait once more. What the command
    /// prints on its way out is kept.
    ///
    /// It returns the exit when the agent reports one, and `None` when it
    /// never does. The caller has a result either way and powers the guest
    /// off, which ends whatever is left.
    fn end_command(
        link: &mut Link,
        grace: Duration,
        sinks: &mut Sinks,
    ) -> Result<Option<ExecExit>> {
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            let deadline = Instant::now() + grace;
            let frame = Frame::on(sinks.stream_id, Body::ExecSignal(ExecSignal { signal }));
            match link.write(deadline, &frame) {
                Ok(()) => {}
                Err(e) if timed_out(&e) => return Ok(None),
                Err(e) => return Err(e).context("sending a signal for the command"),
            }
            loop {
                match link.read(deadline) {
                    Ok(frame) => {
                        if let Some(exit) = sinks.take(frame)? {
                            return Ok(Some(exit));
                        }
                    }
                    Err(e) if timed_out(&e) => break,
                    Err(e) => return Err(e).context("reading from the agent"),
                }
            }
        }
        Ok(None)
    }

    /// Asks the agent to end every process, giving them `grace_ms` between
    /// SIGTERM and SIGKILL, then to sync, unmount, and stop. Returns the
    /// agent's last word, which says whether the writable disk was
    /// unmounted. After this returns the guest stops as soon as the session
    /// is dropped.
    pub fn poweroff(&mut self, grace_ms: u32, timeout: Duration) -> Result<Bye> {
        let deadline = Instant::now() + timeout;
        let late = || {
            anyhow!(
                "the agent did not finish powering off within {}s",
                timeout.as_secs()
            )
        };
        match self.link.write(
            deadline,
            &Frame::control(Body::Poweroff(Poweroff { grace_ms })),
        ) {
            Ok(()) => {}
            Err(e) if timed_out(&e) => return Err(late()),
            Err(e) => return Err(e).context("sending poweroff"),
        }
        loop {
            match self.link.read(deadline) {
                Ok(Some(Frame {
                    body: Some(Body::Bye(bye)),
                    ..
                })) => return Ok(bye),
                // The last frames of a command that was given up on. The
                // power-off is what ended it, so they arrive ahead of the
                // bye, and nobody is waiting for them any more.
                Ok(Some(Frame {
                    stream,
                    body: Some(Body::ExecOutput(_) | Body::ExecExit(_)),
                })) if stream != CONTROL_STREAM => {}
                Ok(Some(other)) => return Err(anyhow!("expected bye, got {}", kind(&other))),
                Ok(None) => return Err(HungUp("before saying bye".to_owned()).into()),
                Err(e) if timed_out(&e) => return Err(late()),
                Err(e) => return Err(e).context("waiting for the agent's bye"),
            }
        }
    }
}

/// Where the frames of the one command in progress go.
struct Sinks<'a> {
    stream_id: u32,
    argv: &'a [String],
    stdout: &'a mut Sink,
    stderr: &'a mut Sink,
}

impl Sinks<'_> {
    /// Takes what a read returned: writes output to its sink, and returns
    /// the exit when the frame is one. Anything else from the agent while a
    /// command runs is a broken session.
    fn take(&mut self, frame: Option<Frame>) -> Result<Option<ExecExit>> {
        let Some(frame) = frame else {
            return Err(HungUp(format!("while running {:?}", shown_argv(self.argv))).into());
        };
        if frame.stream != self.stream_id {
            bail!(
                "agent sent a frame for stream {} while only {} is open",
                frame.stream,
                self.stream_id
            );
        }
        match frame.body {
            Some(Body::ExecOutput(output)) => {
                let sink = if output.fd == 2 {
                    &mut *self.stderr
                } else {
                    &mut *self.stdout
                };
                sink.write(&output.data);
                Ok(None)
            }
            Some(Body::ExecExit(exit)) => Ok(Some(exit)),
            _ => bail!("unexpected {} during exec", kind(&frame)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use std::sync::mpsc::{Receiver, channel};

    use enclo_proto::{ExecOutput, write_frame};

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

    #[test]
    fn poweroff_is_not_waited_for_once_a_frame_was_cut() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let mut session = session_over(ours);
        session.link.cut = true;
        let started = Instant::now();
        let err = session.poweroff(5000, Duration::from_secs(25)).unwrap_err();
        assert!(format!("{err:#}").contains("only in part"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(1));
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
    fn a_command_whose_output_cannot_be_stored_still_runs_to_its_end() {
        // Before this was handled, the first chunk ended the session, and
        // with it the VM, with the guest's disk still mounted.
        let mut spec = exec_spec("lost-output", 5);
        spec.stdout_file = Some("/nonexistent-enclo-dir/stdout".into());
        let mut session =
            session_with_agent(vec![output(1, b"out"), output(2, b"err"), exit(0, 0)]);
        let result = session.exec(1, &spec, Some(100)).unwrap();
        assert_eq!((result.outcome, result.code), (Outcome::Exited, Some(0)));
        assert_eq!((result.stdout_bytes, result.stderr_bytes), (3, 3));
        assert!(result.stdout_truncated && !result.stderr_truncated);
        assert_eq!(
            std::fs::read(spec.stderr_file.as_ref().unwrap()).unwrap(),
            b"err"
        );
        let _ = std::fs::remove_file(spec.stderr_file.as_ref().unwrap());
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

    /// Short, so a test that goes through SIGTERM and SIGKILL takes a
    /// fraction of a second.
    const TEST_KILL_GRACE: Duration = Duration::from_millis(150);

    /// A stand-in agent on the other end of a socket pair: it reads the exec
    /// start, plays `frames` back, then keeps the connection open and says
    /// nothing until the shim hangs up, as an agent does while a command is
    /// still running.
    fn session_with_agent(frames: Vec<Frame>) -> Session {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        thread::spawn(move || {
            let _ = read_frame(&mut theirs);
            for frame in frames {
                if write_frame(&mut theirs, &frame).is_err() {
                    return;
                }
            }
            let mut scratch = [0u8; 64];
            while matches!(theirs.read(&mut scratch), Ok(n) if n > 0) {}
        });
        session_over(ours)
    }

    /// A session as `establish` leaves it, over a socket a test holds the
    /// other end of.
    fn session_over(stream: UnixStream) -> Session {
        let now = Instant::now();
        Session {
            link: Link::new(stream).unwrap(),
            marks: BootMarks {
                agent_connected: now,
                hello: now,
                ready: now,
            },
            hello: Hello::default(),
            ready: Ready::default(),
            kill_grace: TEST_KILL_GRACE,
            stop: None,
        }
    }

    /// A stand-in agent that answers each frame the shim sends: `answer`
    /// gets the frame and returns what to send back. Every frame it was
    /// sent also comes out of the receiver, so a test can say what the shim
    /// asked for and in which order.
    fn session_with_scripted_agent(
        mut answer: impl FnMut(&Frame) -> Vec<Frame> + Send + 'static,
    ) -> (Session, Receiver<Frame>) {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let (seen, asked) = channel();
        thread::spawn(move || {
            while let Ok(Some(frame)) = read_frame(&mut theirs) {
                let replies = answer(&frame);
                let _ = seen.send(frame);
                for reply in replies {
                    if write_frame(&mut theirs, &reply).is_err() {
                        return;
                    }
                }
            }
        });
        (session_over(ours), asked)
    }

    /// The signals among the frames a scripted agent was sent, in order.
    fn signals(asked: &Receiver<Frame>) -> Vec<i32> {
        asked
            .try_iter()
            .filter_map(|frame| match frame.body {
                Some(Body::ExecSignal(signal)) => Some(signal.signal),
                _ => None,
            })
            .collect()
    }

    fn exec_spec(name: &str, timeout_secs: u64) -> ExecSpec {
        ExecSpec {
            argv: vec!["true".to_owned()],
            env: Vec::new(),
            cwd: String::new(),
            timeout_secs,
            stdout_file: Some(temp_path(&format!("{name}-out"))),
            stderr_file: Some(temp_path(&format!("{name}-err"))),
        }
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

    fn cleanup(spec: &ExecSpec) {
        for file in [&spec.stdout_file, &spec.stderr_file] {
            let _ = std::fs::remove_file(file.as_ref().unwrap());
        }
    }

    #[test]
    fn an_exit_code_and_a_signal_are_told_apart() {
        let spec = exec_spec("exited", 5);
        let mut session =
            session_with_agent(vec![output(1, b"out"), output(2, b"err"), exit(3, 0)]);
        let result = session.exec(1, &spec, None).unwrap();
        assert_eq!((result.outcome, result.code), (Outcome::Exited, Some(3)));
        assert!(!result.succeeded());
        assert_eq!((result.stdout_bytes, result.stderr_bytes), (3, 3));
        assert_eq!(
            std::fs::read(spec.stdout_file.as_ref().unwrap()).unwrap(),
            b"out"
        );
        assert_eq!(
            std::fs::read(spec.stderr_file.as_ref().unwrap()).unwrap(),
            b"err"
        );
        cleanup(&spec);

        let spec = exec_spec("signaled", 5);
        let mut session = session_with_agent(vec![exit(137, 9)]);
        let result = session.exec(1, &spec, None).unwrap();
        assert_eq!(result.outcome, Outcome::Signaled);
        assert_eq!((result.code, result.signal), (Some(137), 9));
        cleanup(&spec);
    }

    #[test]
    fn a_timeout_is_a_result_and_keeps_the_output_so_far() {
        let spec = exec_spec("timeout", 1);
        let mut session = session_with_agent(vec![output(1, b"partial")]);
        let started = Instant::now();
        let result = session.exec(1, &spec, Some(4)).unwrap();
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!((result.outcome, result.code), (Outcome::TimedOut, None));
        assert_eq!(result.stdout_bytes, 7);
        assert!(result.stdout_truncated && !result.stderr_truncated);
        assert_eq!(
            std::fs::read(spec.stdout_file.as_ref().unwrap()).unwrap(),
            b"part"
        );
        cleanup(&spec);
    }

    #[test]
    fn a_command_over_its_time_gets_sigterm_and_then_sigkill() {
        let spec = exec_spec("ladder", 1);
        // A command that prints, shrugs off SIGTERM with one more line, and
        // goes only when it is killed.
        let (mut session, asked) = session_with_scripted_agent(|frame| match &frame.body {
            Some(Body::ExecStart(_)) => vec![output(1, b"partial ")],
            Some(Body::ExecSignal(signal)) if signal.signal == libc::SIGTERM => {
                vec![output(1, b"told to stop ")]
            }
            Some(Body::ExecSignal(_)) => vec![output(2, b"killed"), exit(137, 9)],
            _ => Vec::new(),
        });
        let started = Instant::now();
        let result = session.exec(1, &spec, None).unwrap();
        let took = started.elapsed();

        assert_eq!((result.outcome, result.code), (Outcome::TimedOut, None));
        assert_eq!(signals(&asked), [libc::SIGTERM, libc::SIGKILL]);
        // One second of timeout, then the whole grace after SIGTERM.
        assert!(
            took >= Duration::from_secs(1) + TEST_KILL_GRACE,
            "took {took:?}"
        );
        // What it printed on the way out is kept with the rest.
        assert_eq!(
            std::fs::read(spec.stdout_file.as_ref().unwrap()).unwrap(),
            b"partial told to stop "
        );
        assert_eq!(
            std::fs::read(spec.stderr_file.as_ref().unwrap()).unwrap(),
            b"killed"
        );
        assert_eq!((result.stdout_bytes, result.stderr_bytes), (21, 6));
        cleanup(&spec);
    }

    #[test]
    fn a_command_that_goes_at_sigterm_is_not_killed() {
        let spec = exec_spec("gentle", 1);
        let (mut session, asked) = session_with_scripted_agent(|frame| match &frame.body {
            Some(Body::ExecSignal(_)) => vec![exit(143, 15)],
            _ => Vec::new(),
        });
        let result = session.exec(1, &spec, None).unwrap();
        // Still a timeout: the command did not end by itself.
        assert_eq!((result.outcome, result.code), (Outcome::TimedOut, None));
        assert_eq!(signals(&asked), [libc::SIGTERM]);
        cleanup(&spec);
    }

    #[test]
    fn a_command_that_survives_sigkill_is_given_up_on_and_still_a_timeout() {
        let spec = exec_spec("stuck", 1);
        let (mut session, asked) = session_with_scripted_agent(|frame| match &frame.body {
            Some(Body::ExecStart(_)) => vec![output(1, b"kept")],
            _ => Vec::new(),
        });
        let started = Instant::now();
        let result = session.exec(1, &spec, None).unwrap();
        let took = started.elapsed();
        assert_eq!((result.outcome, result.code), (Outcome::TimedOut, None));
        assert_eq!(signals(&asked), [libc::SIGTERM, libc::SIGKILL]);
        // The grace once after each signal, and it does not wait for ever.
        assert!(
            took >= Duration::from_secs(1) + 2 * TEST_KILL_GRACE,
            "took {took:?}"
        );
        assert!(took < Duration::from_secs(4), "took {took:?}");
        assert_eq!(
            std::fs::read(spec.stdout_file.as_ref().unwrap()).unwrap(),
            b"kept"
        );
        cleanup(&spec);
    }

    #[test]
    fn a_timeout_in_the_middle_of_a_frame_is_still_a_timeout() {
        let spec = exec_spec("midframe", 1);
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let agent = thread::spawn(move || {
            let mut asked = Vec::new();
            asked.push(read_frame(&mut theirs).unwrap().unwrap());
            // The command is printing when its time is up: the frame's
            // length and its first bytes are out, and the rest follows only
            // after the shim, past its deadline, has sent the signal.
            let mut wire = Vec::new();
            write_frame(&mut wire, &output(1, b"cut by the deadline")).unwrap();
            theirs.write_all(&wire[..6]).unwrap();
            asked.push(read_frame(&mut theirs).unwrap().unwrap());
            theirs.write_all(&wire[6..]).unwrap();
            write_frame(&mut theirs, &exit(143, 15)).unwrap();
            // The power-off comes on the same connection and is answered.
            asked.push(read_frame(&mut theirs).unwrap().unwrap());
            let bye = Bye {
                clean: true,
                detail: String::new(),
            };
            write_frame(&mut theirs, &Frame::control(Body::Bye(bye))).unwrap();
            asked
        });
        let mut session = session_over(ours);

        let result = session.exec(1, &spec, None).unwrap();
        assert_eq!((result.outcome, result.code), (Outcome::TimedOut, None));
        // The frame the deadline fell into arrived whole.
        assert_eq!(
            std::fs::read(spec.stdout_file.as_ref().unwrap()).unwrap(),
            b"cut by the deadline"
        );
        let bye = session.poweroff(0, Duration::from_secs(5)).unwrap();
        assert!(bye.clean);

        let asked = agent.join().unwrap();
        assert_eq!(asked.len(), 3);
        assert_eq!(
            asked[1],
            Frame::on(
                1,
                Body::ExecSignal(ExecSignal {
                    signal: libc::SIGTERM
                })
            )
        );
        assert_eq!(
            asked[2],
            Frame::control(Body::Poweroff(Poweroff { grace_ms: 0 }))
        );
        cleanup(&spec);
    }

    #[test]
    fn a_command_that_floods_its_output_past_its_time_is_ended_and_powered_off() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicI32, Ordering};

        let spec = exec_spec("flood", 1);
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        // The last signal the shim sent, seen by a second thread so the
        // flood never stops to look.
        let signalled = Arc::new(AtomicI32::new(0));
        let (powered_off, poweroff) = channel();
        let listening = {
            let signalled = Arc::clone(&signalled);
            let mut theirs = theirs.try_clone().unwrap();
            thread::spawn(move || {
                while let Ok(Some(frame)) = read_frame(&mut theirs) {
                    match frame.body {
                        Some(Body::ExecSignal(signal)) => {
                            signalled.store(signal.signal, Ordering::SeqCst);
                        }
                        Some(Body::Poweroff(_)) => {
                            let _ = powered_off.send(());
                        }
                        _ => {}
                    }
                }
            })
        };
        // Like `trap "" TERM; exec yes`: full frames without a pause, right
        // through SIGTERM, and an exit only once it is killed. Each of the
        // two deadlines the shim runs into falls inside a frame.
        let flooding = thread::spawn(move || {
            let chunk = output(1, &[b'y'; 64 * 1024]);
            while signalled.load(Ordering::SeqCst) != libc::SIGKILL {
                if write_frame(&mut theirs, &chunk).is_err() {
                    return;
                }
            }
            write_frame(&mut theirs, &exit(137, 9)).unwrap();
            poweroff.recv().unwrap();
            let bye = Bye {
                clean: true,
                detail: String::new(),
            };
            write_frame(&mut theirs, &Frame::control(Body::Bye(bye))).unwrap();
        });
        let mut session = session_over(ours);

        let result = session
            .exec(1, &spec, Some(16))
            .expect("the flood broke the session");
        assert_eq!((result.outcome, result.code), (Outcome::TimedOut, None));
        // Whole frames only: a byte count that is not a multiple of the
        // chunk would mean one was taken apart.
        assert!(result.stdout_bytes >= 64 * 1024, "{}", result.stdout_bytes);
        assert_eq!(result.stdout_bytes % (64 * 1024), 0);
        assert!(result.stdout_truncated);
        let bye = session
            .poweroff(0, Duration::from_secs(5))
            .expect("the power-off after the flood failed");
        assert!(bye.clean);

        flooding.join().unwrap();
        drop(session);
        listening.join().unwrap();
        cleanup(&spec);
    }

    #[test]
    fn poweroff_names_the_grace_and_skips_the_last_frames_of_a_command() {
        let (mut session, asked) = session_with_scripted_agent(|frame| match &frame.body {
            // A command the shim gave up on is ended by the power-off, and
            // its last output and its exit come before the bye.
            Some(Body::Poweroff(_)) => vec![
                output(1, b"late"),
                exit(137, 9),
                Frame::control(Body::Bye(Bye {
                    clean: true,
                    detail: String::new(),
                })),
            ],
            _ => Vec::new(),
        });
        let bye = session.poweroff(5000, Duration::from_secs(5)).unwrap();
        assert!(bye.clean);
        let sent: Vec<Frame> = asked.try_iter().collect();
        assert_eq!(
            sent,
            [Frame::control(Body::Poweroff(Poweroff { grace_ms: 5000 }))]
        );
    }

    #[test]
    fn poweroff_hands_back_a_bye_that_says_the_disk_is_not_clean() {
        let (mut session, _asked) = session_with_scripted_agent(|frame| match &frame.body {
            Some(Body::Poweroff(_)) => vec![Frame::control(Body::Bye(Bye {
                clean: false,
                detail: "umount /run/enclo/rw: Device or resource busy".to_owned(),
            }))],
            _ => Vec::new(),
        });
        let bye = session.poweroff(0, Duration::from_secs(5)).unwrap();
        assert!(!bye.clean);
        assert!(bye.detail.contains("busy"), "{}", bye.detail);
    }

    #[test]
    fn poweroff_still_refuses_a_frame_that_has_no_place_there() {
        let (mut session, _asked) = session_with_scripted_agent(|frame| match &frame.body {
            // Output on the control stream belongs to no command.
            Some(Body::Poweroff(_)) => vec![Frame::control(Body::ExecOutput(ExecOutput {
                fd: 1,
                data: Vec::new(),
            }))],
            _ => Vec::new(),
        });
        let err = session.poweroff(0, Duration::from_secs(5)).unwrap_err();
        assert!(format!("{err:#}").contains("expected bye, got exec output"));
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
        let boot = Boot::new(Duration::from_secs(5), None, None);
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
