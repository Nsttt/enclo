//! One agent link shared by every command that runs at once.
//!
//! The agent multiplexes commands over one connection, a stream number for
//! each. On the shim's side one thread, `reader`, reads every frame and puts
//! it where it belongs: output into the command's sinks, an exit or a grant
//! of credit into the command's [`Route`], and the answers on the control
//! stream into the slot its asker waits on. Writers take turns behind one
//! mutex, each frame with a deadline of its own.
//!
//! The reader never waits for anyone. It writes a command's output to that
//! command's file, which is the one wait the design allows, and puts a
//! stream's output in a queue that the guest cannot overfill without
//! breaking the protocol: it may send only what the shim granted. A reader
//! that waited on a slow client would hold up every other command, and the
//! agent's power-off answer with them.
//!
//! When the connection ends, at the agent's end of the stream or at an error
//! reading it, every route is marked ended and its waiter wakes. Nothing
//! more will come on this link.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use enclo_proto::{
    Body, Bye, CONTROL_STREAM, Clock, ExecSignal, ExecStart, ExecStdin, ExecWindow, Frame,
    FsFreeze, FsState, FsThaw, Hello, MAX_OUTPUT_CHUNK, Poweroff, Ready,
};

use crate::session::{self, BootMarks, HungUp, Link, Session, Sink, VmGone};

/// How long one frame to the agent may take before the writer gives up on
/// it and calls the agent unhealthy.
pub const WRITE_DEADLINE: Duration = Duration::from_secs(30);

/// How long a freeze or a thaw waits for the agent's answer.
const EXCHANGE_PATIENCE: Duration = Duration::from_secs(10);

/// How much more than its credit a stream may send before it is taken for
/// a guest that broke the protocol. Nothing: the credit is exact.
const OUTPUT_SLACK: u64 = 0;

/// Locks a mutex whose holder may have panicked. The process aborts on a
/// panic anyway, so the data is never seen half changed by anyone who lives.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// Waits on `changed` until `deadline` at most.
pub fn wait_until<'a, T>(
    changed: &Condvar,
    guard: MutexGuard<'a, T>,
    deadline: Instant,
) -> MutexGuard<'a, T> {
    let left = deadline.saturating_duration_since(Instant::now());
    changed
        .wait_timeout(guard, left)
        .unwrap_or_else(|p| p.into_inner())
        .0
}

/// Where a command's stdout goes.
pub enum Out {
    /// A file, with the output limit.
    Sink(Sink),
    /// A queue that the thread writing to a stream's client empties.
    Queue(VecDeque<Vec<u8>>),
}

/// What the reader knows of one command, and what its waiters wait on.
pub struct RouteState {
    pub stdout: Out,
    pub stderr: Sink,
    /// Every byte of stdout that arrived, kept or not.
    pub stdout_seen: u64,
    pub exit: Option<enclo_proto::ExecExit>,
    /// Whether the power-off had begun when the exit came.
    pub exit_after_poweroff: bool,
    /// The link ended before the exit came.
    pub ended: bool,
    /// What the agent lets the shim send to the command's stdin.
    pub stdin_credit: u64,
    /// What the shim lets the agent send of stdout. `None` is no limit.
    pub out_credit: Option<u64>,
    /// The guest sent more stdout than it had credit for.
    pub overrun: bool,
}

pub struct Route {
    pub state: Mutex<RouteState>,
    pub changed: Condvar,
}

impl Route {
    pub fn lock(&self) -> MutexGuard<'_, RouteState> {
        lock(&self.state)
    }
}

/// Why the link ended.
#[derive(Clone, Debug)]
enum EndCause {
    /// The agent closed the connection between two frames.
    HungUp,
    /// The VM process ended.
    VmGone,
    /// Reading failed. The kind and the number are kept so that the error
    /// made from it later reads the way the original did.
    Broken {
        kind: io::ErrorKind,
        raw: Option<i32>,
        text: String,
    },
    /// The shim closed it.
    Closed,
}

/// What came on the control stream, and how the link ended.
#[derive(Default)]
struct Control {
    fs_state: Option<FsState>,
    bye: Option<Bye>,
    ended: Option<EndCause>,
}

pub struct Mux {
    writer: Mutex<Link>,
    /// A handle on the socket that needs no lock, to close it while a
    /// writer is stuck in the middle of a frame.
    closer: UnixStream,
    routes: Mutex<HashMap<u32, Arc<Route>>>,
    control: Mutex<Control>,
    control_changed: Condvar,
    /// One freeze or thaw at a time: the agent answers each from a thread
    /// of its own, so two in flight could be answered in either order.
    exchange: Mutex<()>,
    next_stream: AtomicU32,
    unhealthy: AtomicBool,
    powering_off: AtomicBool,
    pub hello: Hello,
    pub ready: Ready,
    pub marks: BootMarks,
}

impl Mux {
    /// Takes over a session that is ready and starts the reader. `on_end`
    /// runs once, on the reader's thread, when the link ends.
    pub fn start(session: Session, on_end: impl FnOnce() + Send + 'static) -> Result<Arc<Mux>> {
        let Session {
            link,
            marks,
            hello,
            ready,
        } = session;
        let (reader, writer) = link.split()?;
        let closer = writer.stream.try_clone()?;
        let mux = Arc::new(Mux {
            writer: Mutex::new(writer),
            closer,
            routes: Mutex::new(HashMap::new()),
            control: Mutex::new(Control::default()),
            control_changed: Condvar::new(),
            exchange: Mutex::new(()),
            // Stream zero is control, and a number is never used twice in
            // one VM's life: the agent answers a start on a stream that is
            // still in use on that stream, and the answer would be taken
            // for the other command's.
            next_stream: AtomicU32::new(1),
            unhealthy: AtomicBool::new(false),
            powering_off: AtomicBool::new(false),
            hello,
            ready,
            marks,
        });
        let theirs = Arc::clone(&mux);
        thread::Builder::new()
            .name("reader".to_owned())
            .spawn(move || theirs.read_all(reader, on_end))?;
        Ok(mux)
    }

    fn read_all(&self, mut reader: Link, on_end: impl FnOnce()) {
        let cause = loop {
            // The deadline only bounds one wait. An agent may be quiet for
            // as long as it likes.
            match reader.read(Instant::now() + Duration::from_secs(3600)) {
                Ok(Some(frame)) => self.dispatch(frame),
                Ok(None) => break EndCause::HungUp,
                Err(e) if session::timed_out(&e) => {}
                Err(e) if e.get_ref().is_some_and(|inner| inner.is::<VmGone>()) => {
                    break EndCause::VmGone;
                }
                Err(e) => {
                    break EndCause::Broken {
                        kind: e.kind(),
                        raw: e.raw_os_error(),
                        text: e.to_string(),
                    };
                }
            }
        };
        self.end(cause);
        on_end();
    }

    fn end(&self, cause: EndCause) {
        {
            let mut control = lock(&self.control);
            if control.ended.is_none() {
                control.ended = Some(cause);
            }
            self.control_changed.notify_all();
        }
        for route in lock(&self.routes).values() {
            route.lock().ended = true;
            route.changed.notify_all();
        }
    }

    /// Puts one frame where it belongs. Never waits for anything but an
    /// exec's output file.
    fn dispatch(&self, frame: Frame) {
        if frame.stream == CONTROL_STREAM {
            let mut control = lock(&self.control);
            match frame.body {
                Some(Body::FsState(state)) => control.fs_state = Some(state),
                Some(Body::Bye(bye)) => control.bye = Some(bye),
                Some(Body::Error(error)) => say!(
                    "enclo-shim: the agent reported: {}",
                    session::printable(&error.message)
                ),
                other => say!(
                    "enclo-shim: the agent sent {} on the control stream, which is dropped",
                    session::kind(&Frame {
                        stream: 0,
                        body: other
                    })
                ),
            }
            self.control_changed.notify_all();
            return;
        }
        let Some(route) = lock(&self.routes).get(&frame.stream).cloned() else {
            // A command whose waiter has gone, or a stream never opened.
            return;
        };
        let mut state = route.lock();
        if state.exit.is_some() {
            return;
        }
        match frame.body {
            Some(Body::ExecOutput(output)) if output.fd == 2 => state.stderr.write(&output.data),
            Some(Body::ExecOutput(output)) => {
                let len = output.data.len() as u64;
                state.stdout_seen += len;
                if let Some(credit) = state.out_credit {
                    if state.overrun || len > credit + OUTPUT_SLACK {
                        // The guest broke the protocol. Its command is
                        // killed by its own thread, which can wait for the
                        // writer as this one must not.
                        state.overrun = true;
                        route.changed.notify_all();
                        return;
                    }
                    state.out_credit = Some(credit - len);
                }
                match &mut state.stdout {
                    Out::Sink(sink) => sink.write(&output.data),
                    Out::Queue(queue) => queue.push_back(output.data),
                }
            }
            Some(Body::ExecExit(exit)) => {
                state.exit = Some(exit);
                state.exit_after_poweroff = self.powering_off.load(Ordering::SeqCst);
            }
            Some(Body::ExecWindow(window)) => {
                state.stdin_credit = state.stdin_credit.saturating_add(window.bytes);
            }
            _ => return,
        }
        route.changed.notify_all();
    }

    /// Registers a command's route under a stream number of its own.
    /// `out_window` is the credit a stream starts with, `None` for a
    /// command whose output has no limit but the file's.
    pub fn open(&self, stdout: Out, stderr: Sink, out_window: Option<u64>) -> (u32, Arc<Route>) {
        let stream = self.next_stream.fetch_add(1, Ordering::SeqCst);
        let ended = lock(&self.control).ended.is_some();
        let route = Arc::new(Route {
            state: Mutex::new(RouteState {
                stdout,
                stderr,
                stdout_seen: 0,
                exit: None,
                exit_after_poweroff: false,
                ended,
                stdin_credit: 0,
                out_credit: out_window,
                overrun: false,
            }),
            changed: Condvar::new(),
        });
        lock(&self.routes).insert(stream, Arc::clone(&route));
        (stream, route)
    }

    /// Forgets a route. Frames that still come for it are dropped.
    pub fn remove(&self, stream: u32) {
        lock(&self.routes).remove(&stream);
    }

    /// Writes one frame, by `deadline` at most. A frame that could not be
    /// written in time marks the agent unhealthy.
    pub fn write(&self, deadline: Instant, frame: &Frame) -> io::Result<()> {
        self.write_with(&mut lock(&self.writer), deadline, frame)
    }

    fn write_with(&self, writer: &mut Link, deadline: Instant, frame: &Frame) -> io::Result<()> {
        let written = writer.write(deadline, frame);
        if let Err(e) = &written
            && session::timed_out(e)
        {
            self.unhealthy.store(true, Ordering::SeqCst);
        }
        written
    }

    fn send(&self, stream: u32, body: Body) -> io::Result<()> {
        self.write(Instant::now() + WRITE_DEADLINE, &Frame::on(stream, body))
    }

    /// Hands a command to the agent, unless a power-off was sent first.
    /// The check is made under the writer's lock, which `poweroff` takes
    /// after it sets the flag, so a start goes out before the power-off,
    /// which then ends the command, or not at all. An agent that is
    /// powering off is never asked to start something.
    pub fn exec_start(&self, stream: u32, start: ExecStart, deadline: Instant) -> io::Result<()> {
        let mut writer = lock(&self.writer);
        if self.powering_off() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the sandbox is powering off",
            ));
        }
        self.write_with(
            &mut writer,
            deadline,
            &Frame::on(stream, Body::ExecStart(start)),
        )
    }

    pub fn signal(&self, stream: u32, signal: i32) -> io::Result<()> {
        self.send(stream, Body::ExecSignal(ExecSignal { signal }))
    }

    /// Sends bytes for a command's stdin. The caller holds the credit.
    pub fn stdin(&self, stream: u32, data: &[u8], eof: bool) -> io::Result<()> {
        debug_assert!(data.len() <= MAX_OUTPUT_CHUNK);
        self.send(
            stream,
            Body::ExecStdin(ExecStdin {
                data: data.to_vec(),
                eof,
            }),
        )
    }

    /// Lets the agent send `bytes` more of a stream's stdout.
    pub fn window(&self, stream: u32, route: &Route, bytes: u64) -> io::Result<()> {
        {
            let mut state = route.lock();
            if let Some(credit) = state.out_credit.as_mut() {
                *credit = credit.saturating_add(bytes);
            }
        }
        self.send(stream, Body::ExecWindow(ExecWindow { bytes }))
    }

    /// Sets the guest's clock. A clock that cannot be sent at once is sent
    /// at the next tick, so this waits only a moment.
    pub fn clock(&self, unix_ns: u64) -> io::Result<()> {
        self.write(
            Instant::now() + Duration::from_secs(2),
            &Frame::control(Body::Clock(Clock { unix_ns })),
        )
    }

    /// Sends a freeze or a thaw and waits for its answer, which says
    /// `frozen` is `want` unless it is an error.
    ///
    /// An answer that says the other thing belongs to an earlier exchange
    /// that gave up waiting, and is dropped. Taking a late thaw's answer for
    /// a freeze's would tell a client the disk is frozen while it is not.
    fn exchange(&self, body: Body, want: bool, patience: Duration) -> Result<FsState> {
        let _turn = lock(&self.exchange);
        lock(&self.control).fs_state = None;
        let deadline = Instant::now() + patience;
        self.write(
            deadline.min(Instant::now() + WRITE_DEADLINE),
            &Frame::control(body),
        )?;
        let mut control = lock(&self.control);
        loop {
            if let Some(state) = control.fs_state.take() {
                if !state.error.is_empty() {
                    return Err(anyhow!("{}", session::printable(&state.error)));
                }
                if state.frozen == want {
                    return Ok(state);
                }
                say!(
                    "enclo-shim: the agent's answer to an earlier {} came late, and is dropped",
                    if state.frozen { "freeze" } else { "thaw" }
                );
                continue;
            }
            if control.ended.is_some() {
                return Err(self.end_error_of(&control));
            }
            if Instant::now() >= deadline {
                return Err(anyhow!(
                    "the agent did not answer within {}s",
                    patience.as_secs()
                ));
            }
            control = wait_until(&self.control_changed, control, deadline);
        }
    }

    /// Freezes the writable disk, for `timeout_ms` at most: the agent thaws
    /// it by itself then.
    pub fn freeze(&self, timeout_ms: u32) -> Result<FsState> {
        self.exchange(
            Body::FsFreeze(FsFreeze { timeout_ms }),
            true,
            EXCHANGE_PATIENCE,
        )
    }

    pub fn thaw(&self) -> Result<FsState> {
        self.exchange(Body::FsThaw(FsThaw {}), false, EXCHANGE_PATIENCE)
    }

    /// Asks the agent to end every process, giving them `grace_ms` between
    /// SIGTERM and SIGKILL, then to sync, unmount and stop. Returns its last
    /// word, which says whether the writable disk was unmounted.
    ///
    /// Every exit the teardown causes reaches its route before the bye
    /// does, since the agent sends them in that order on one connection.
    pub fn poweroff(&self, grace_ms: u32, timeout: Duration) -> Result<Bye> {
        self.powering_off.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + timeout;
        let late = || {
            anyhow!(
                "the agent did not finish powering off within {}s",
                timeout.as_secs()
            )
        };
        match self.write(
            deadline,
            &Frame::control(Body::Poweroff(Poweroff { grace_ms })),
        ) {
            Ok(()) => {}
            Err(e) if session::timed_out(&e) => return Err(late()),
            Err(e) => {
                return Err(anyhow::Error::new(e).context("sending poweroff"));
            }
        }
        let mut control = lock(&self.control);
        loop {
            if let Some(bye) = control.bye.take() {
                return Ok(bye);
            }
            if control.ended.is_some() {
                return Err(self
                    .end_error_of(&control)
                    .context("waiting for the agent's bye"));
            }
            if Instant::now() >= deadline {
                return Err(late());
            }
            control = wait_until(&self.control_changed, control, deadline);
        }
    }

    /// Whether a power-off has been sent.
    pub fn powering_off(&self) -> bool {
        self.powering_off.load(Ordering::SeqCst)
    }

    pub fn unhealthy(&self) -> bool {
        self.unhealthy.load(Ordering::SeqCst)
    }

    pub fn set_unhealthy(&self) {
        self.unhealthy.store(true, Ordering::SeqCst);
    }

    /// Whether the link has ended.
    pub fn ended(&self) -> bool {
        lock(&self.control).ended.is_some()
    }

    /// Closes the connection both ways. The agent takes that as its cue to
    /// stop the guest, and the reader ends.
    pub fn close(&self) {
        let _ = self.closer.shutdown(std::net::Shutdown::Both);
        let mut control = lock(&self.control);
        if control.ended.is_none() {
            control.ended = Some(EndCause::Closed);
        }
        self.control_changed.notify_all();
    }

    /// The error that says how the link ended, in the form
    /// [`session::went_away`] reads.
    pub fn end_error(&self) -> anyhow::Error {
        self.end_error_of(&lock(&self.control))
    }

    fn end_error_of(&self, control: &Control) -> anyhow::Error {
        match &control.ended {
            Some(EndCause::HungUp) => HungUp("before it was done".to_owned()).into(),
            Some(EndCause::VmGone) => anyhow::Error::new(io::Error::from(VmGone)),
            Some(EndCause::Broken { kind, raw, text }) => {
                let err = match raw {
                    Some(raw) => io::Error::from_raw_os_error(*raw),
                    None => io::Error::new(*kind, text.clone()),
                };
                anyhow::Error::new(err).context("reading from the agent")
            }
            Some(EndCause::Closed) => anyhow!("the shim closed the agent's connection"),
            None => anyhow!("the agent's connection is still open"),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::session::Target;
    use enclo_proto::{ExecExit, ExecOutput, STREAM_WINDOW, read_frame, write_frame};
    use std::sync::mpsc::{Receiver, channel};

    /// A mux over a socket pair whose other end a stand-in agent holds:
    /// `answer` gets each frame the shim sends and returns what to send
    /// back. Every frame it was sent comes out of the receiver too.
    pub fn mux_with_agent(
        mut answer: impl FnMut(&Frame) -> Vec<Frame> + Send + 'static,
    ) -> (Arc<Mux>, Receiver<Frame>) {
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
        (mux_over(ours), asked)
    }

    pub fn mux_over(stream: UnixStream) -> Arc<Mux> {
        let now = Instant::now();
        let session = Session {
            link: Link::new(stream).unwrap(),
            marks: BootMarks {
                agent_connected: now,
                hello: now,
                ready: now,
            },
            hello: Hello::default(),
            ready: Ready::default(),
        };
        Mux::start(session, || {}).unwrap()
    }

    pub fn output(stream: u32, fd: u32, data: &[u8]) -> Frame {
        Frame::on(
            stream,
            Body::ExecOutput(ExecOutput {
                fd,
                data: data.to_vec(),
            }),
        )
    }

    pub fn exit(stream: u32, code: i32, signal: i32) -> Frame {
        Frame::on(
            stream,
            Body::ExecExit(ExecExit {
                code,
                signal,
                duration_ns: 1_000_000,
            }),
        )
    }

    fn bye(clean: bool) -> Frame {
        Frame::control(Body::Bye(Bye {
            clean,
            detail: String::new(),
        }))
    }

    fn counting() -> (Out, Sink) {
        (Out::Queue(VecDeque::new()), Sink::nowhere())
    }

    fn wait_for_exit(route: &Route) -> RouteState {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = route.lock();
        while state.exit.is_none() && !state.ended {
            assert!(Instant::now() < deadline, "no exit came");
            state = wait_until(&route.changed, state, deadline);
        }
        drop(state);
        // Moved out whole, for the test to look at.
        let mut state = route.lock();
        RouteState {
            stdout: std::mem::replace(&mut state.stdout, Out::Queue(VecDeque::new())),
            stderr: std::mem::replace(&mut state.stderr, Sink::nowhere()),
            stdout_seen: state.stdout_seen,
            exit: state.exit.take(),
            exit_after_poweroff: state.exit_after_poweroff,
            ended: state.ended,
            stdin_credit: state.stdin_credit,
            out_credit: state.out_credit,
            overrun: state.overrun,
        }
    }

    fn queued(out: &Out) -> Vec<u8> {
        match out {
            Out::Queue(queue) => queue.iter().flatten().copied().collect(),
            Out::Sink(_) => panic!("not a queue"),
        }
    }

    #[test]
    fn two_commands_at_once_keep_their_outputs_apart() {
        // The agent answers each start by interleaving the two commands'
        // output, the way two commands that print at once do.
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::ExecStart(_)) if frame.stream == 2 => vec![
                output(1, 1, b"one "),
                output(2, 1, b"two "),
                output(1, 2, b"one-err"),
                output(2, 1, b"two again"),
                exit(2, 0, 0),
                output(1, 1, b"one again"),
                exit(1, 3, 0),
            ],
            _ => Vec::new(),
        });
        let (a, first) = {
            let (out, err) = counting();
            mux.open(out, err, None)
        };
        let (b, second) = {
            let (out, _) = counting();
            mux.open(out, Sink::open(None, Target::Stderr, Some(0)), None)
        };
        assert_eq!((a, b), (1, 2));
        let far = Instant::now() + Duration::from_secs(5);
        mux.exec_start(a, ExecStart::default(), far).unwrap();
        mux.exec_start(b, ExecStart::default(), far).unwrap();

        let first = wait_for_exit(&first);
        let second = wait_for_exit(&second);
        assert_eq!(queued(&first.stdout), b"one one again");
        assert_eq!(first.stderr.seen(), 7);
        assert_eq!(first.exit.unwrap().code, 3);
        assert_eq!(queued(&second.stdout), b"two two again");
        assert_eq!(second.exit.unwrap().code, 0);
    }

    #[test]
    fn frames_for_streams_nobody_opened_are_dropped() {
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::ExecStart(_)) => vec![
                output(9, 1, b"stray"),
                exit(9, 0, 0),
                output(0, 1, b"on the control stream"),
                output(1, 1, b"mine"),
                exit(1, 0, 0),
            ],
            _ => Vec::new(),
        });
        let (out, err) = counting();
        let (stream, route) = mux.open(out, err, None);
        mux.exec_start(
            stream,
            ExecStart::default(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        let state = wait_for_exit(&route);
        assert_eq!(queued(&state.stdout), b"mine");
        assert!(!mux.ended());
    }

    #[test]
    fn a_stream_client_that_stops_reading_does_not_stall_another_command() {
        // A stream's output piles up in its queue, which nobody empties,
        // while another command's output and exit still come through.
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::ExecStart(_)) if frame.stream == 1 => {
                (0..16).map(|_| output(1, 1, &[b's'; 64 * 1024])).collect()
            }
            Some(Body::ExecStart(_)) => vec![output(2, 1, b"quick"), exit(2, 0, 0)],
            _ => Vec::new(),
        });
        let (out, err) = counting();
        let (stream, slow) = mux.open(out, err, Some(STREAM_WINDOW));
        let far = Instant::now() + Duration::from_secs(5);
        mux.exec_start(stream, ExecStart::default(), far).unwrap();
        let (out, err) = counting();
        let (other, quick) = mux.open(out, err, None);
        let started = Instant::now();
        mux.exec_start(other, ExecStart::default(), far).unwrap();
        let state = wait_for_exit(&quick);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(queued(&state.stdout), b"quick");
        let slow = slow.lock();
        assert_eq!(slow.stdout_seen, STREAM_WINDOW);
        assert_eq!(slow.out_credit, Some(0));
        assert!(!slow.overrun);
    }

    #[test]
    fn a_guest_that_sends_more_than_its_credit_is_caught() {
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::ExecStart(_)) => vec![
                output(1, 1, &[b'a'; 1000]),
                output(1, 1, &[b'b'; 1001]),
                output(1, 1, b"more"),
            ],
            _ => Vec::new(),
        });
        let (out, err) = counting();
        let (stream, route) = mux.open(out, err, Some(2000));
        mux.exec_start(
            stream,
            ExecStart::default(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = route.lock();
        while !state.overrun {
            assert!(Instant::now() < deadline);
            state = wait_until(&route.changed, state, deadline);
        }
        // What came within the credit was kept, and nothing after.
        assert_eq!(queued(&state.stdout).len(), 1000);
    }

    #[test]
    fn a_grant_of_output_credit_reaches_the_agent_and_the_route() {
        let (mux, asked) = mux_with_agent(|_| Vec::new());
        let (out, err) = counting();
        let (stream, route) = mux.open(out, err, Some(10));
        mux.window(stream, &route, 5).unwrap();
        assert_eq!(route.lock().out_credit, Some(15));
        let frame = asked.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            frame,
            Frame::on(stream, Body::ExecWindow(ExecWindow { bytes: 5 }))
        );
    }

    #[test]
    fn stdin_credit_from_the_agent_is_added_up() {
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::ExecStart(_)) => vec![
                Frame::on(1, Body::ExecWindow(ExecWindow { bytes: 100 })),
                Frame::on(1, Body::ExecWindow(ExecWindow { bytes: 23 })),
                exit(1, 0, 0),
            ],
            _ => Vec::new(),
        });
        let (out, err) = counting();
        let (stream, route) = mux.open(out, err, None);
        mux.exec_start(
            stream,
            ExecStart::default(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(wait_for_exit(&route).stdin_credit, 123);
    }

    #[test]
    fn the_end_of_the_link_wakes_every_route_and_reads_as_went_away() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mux = mux_over(ours);
        let (out, err) = counting();
        let (_, route) = mux.open(out, err, None);
        drop(theirs);
        let state = wait_for_exit(&route);
        assert!(state.ended && state.exit.is_none());
        assert!(mux.ended());
        assert!(session::went_away(&mux.end_error()));
        // A route opened after the end is ended from the start.
        let (out, err) = counting();
        assert!(mux.open(out, err, None).1.lock().ended);
    }

    #[test]
    fn poweroff_names_the_grace_and_takes_the_last_exits_first() {
        let (mux, asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::Poweroff(_)) => vec![output(1, 1, b"late"), exit(1, 137, 9), bye(true)],
            _ => Vec::new(),
        });
        let (out, err) = counting();
        let (_, route) = mux.open(out, err, None);
        let bye = mux.poweroff(5000, Duration::from_secs(5)).unwrap();
        assert!(bye.clean);
        let state = route.lock();
        assert_eq!(state.exit.as_ref().unwrap().signal, 9);
        assert!(state.exit_after_poweroff);
        assert_eq!(
            asked.try_iter().collect::<Vec<_>>(),
            [Frame::control(Body::Poweroff(Poweroff { grace_ms: 5000 }))]
        );
    }

    #[test]
    fn a_start_after_poweroff_is_refused_and_never_sent() {
        let (mux, asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::Poweroff(_)) => vec![bye(true)],
            _ => Vec::new(),
        });
        let (out, err) = counting();
        let (stream, _) = mux.open(out, err, None);
        mux.poweroff(0, Duration::from_secs(5)).unwrap();
        let far = Instant::now() + Duration::from_secs(5);
        let refused = mux
            .exec_start(stream, ExecStart::default(), far)
            .unwrap_err();
        assert!(!session::timed_out(&refused), "{refused}");
        assert_eq!(
            asked.try_iter().collect::<Vec<_>>(),
            [Frame::control(Body::Poweroff(Poweroff { grace_ms: 0 }))]
        );
    }

    #[test]
    fn poweroff_hands_back_a_bye_that_says_the_disk_is_not_clean() {
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::Poweroff(_)) => vec![Frame::control(Body::Bye(Bye {
                clean: false,
                detail: "umount /run/enclo/rw: Device or resource busy".to_owned(),
            }))],
            _ => Vec::new(),
        });
        let bye = mux.poweroff(0, Duration::from_secs(5)).unwrap();
        assert!(!bye.clean);
        assert!(bye.detail.contains("busy"), "{}", bye.detail);
    }

    #[test]
    fn a_frame_with_no_place_on_the_control_stream_is_dropped_and_the_bye_still_counts() {
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::Poweroff(_)) => vec![output(0, 1, b""), bye(true)],
            _ => Vec::new(),
        });
        assert!(mux.poweroff(0, Duration::from_secs(5)).unwrap().clean);
    }

    #[test]
    fn poweroff_is_not_waited_for_once_a_frame_was_cut() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let mux = mux_over(ours);
        lock(&mux.writer).cut = true;
        let started = Instant::now();
        let err = mux.poweroff(5000, Duration::from_secs(25)).unwrap_err();
        assert!(format!("{err:#}").contains("only in part"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn an_agent_that_never_says_bye_runs_out_of_time_and_is_not_gone() {
        let (mux, _asked) = mux_with_agent(|_| Vec::new());
        let started = Instant::now();
        let err = mux.poweroff(0, Duration::from_millis(200)).unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(!session::went_away(&err), "{err:#}");
    }

    #[test]
    fn a_freeze_and_a_thaw_are_answered_in_turn() {
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::FsFreeze(_)) => vec![Frame::control(Body::FsState(FsState {
                frozen: true,
                ..Default::default()
            }))],
            Some(Body::FsThaw(_)) => vec![Frame::control(Body::FsState(FsState {
                frozen: false,
                auto_thawed: true,
                error: String::new(),
            }))],
            _ => Vec::new(),
        });
        assert!(mux.freeze(1000).unwrap().frozen);
        let thawed = mux.thaw().unwrap();
        assert!(!thawed.frozen && thawed.auto_thawed);
    }

    #[test]
    fn a_freeze_the_agent_refuses_is_an_error_with_its_words() {
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::FsFreeze(_)) => vec![Frame::control(Body::FsState(FsState {
                error: "the sandbox is shutting down".to_owned(),
                ..Default::default()
            }))],
            _ => Vec::new(),
        });
        let err = mux.freeze(1000).unwrap_err();
        assert!(format!("{err}").contains("shutting down"), "{err}");
    }

    #[test]
    fn a_late_thaw_answer_is_not_taken_for_a_freeze() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mux = mux_over(ours);
        let state = |frozen| {
            Frame::control(Body::FsState(FsState {
                frozen,
                ..Default::default()
            }))
        };
        // A thaw whose answer does not come in time.
        let late = mux.exchange(Body::FsThaw(FsThaw {}), false, Duration::from_millis(30));
        assert!(late.is_err());
        assert!(matches!(
            read_frame(&mut theirs).unwrap().unwrap().body,
            Some(Body::FsThaw(_))
        ));

        let freezer = {
            let mux = Arc::clone(&mux);
            thread::spawn(move || mux.freeze(1000))
        };
        assert!(matches!(
            read_frame(&mut theirs).unwrap().unwrap().body,
            Some(Body::FsFreeze(_))
        ));
        // The thaw's answer comes now, while the freeze waits for its own.
        write_frame(&mut theirs, &state(false)).unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(!freezer.is_finished(), "the freeze took the thaw's answer");
        write_frame(&mut theirs, &state(true)).unwrap();
        assert!(freezer.join().unwrap().unwrap().frozen);
    }
}
