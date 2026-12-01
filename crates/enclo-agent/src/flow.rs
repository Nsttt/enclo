//! How bytes move between the agent and the shim without anyone blocking
//! anyone else: credit for a command's stdin and stdout, the one writer every
//! thread shares, and the rule for when a command's stream ends.
//!
//! Everything goes over one connection, and one thread reads it. If that
//! thread wrote into a full pipe, a stalled command would stop signals and
//! the power-off for every other command. So stdin is queued and written by
//! a thread of its own, and the shim sends only what the agent granted. In
//! the other direction a shim that relays stdout to a slow reader grants
//! credit as that reader takes bytes, and the pump waits for it.
//!
//! Nothing here makes a system call beyond reading and writing what it is
//! handed, so the rules are tested on any host.

// The agent proper is built for Linux only. On another host this module is
// compiled for its tests and the binary uses none of it.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use enclo_proto::{Body, ExecOutput, Frame, MAX_OUTPUT_CHUNK, write_frame};

/// How far past its credit a sender may be before it counts as broken. One
/// frame of slack covers a sender that counts a little differently.
pub const OVERRUN_SLACK: u64 = 64 * 1024;

/// After a command's first process exits, its stream ends once no output has
/// arrived for this long. It is what lets `server &` return at once.
pub const QUIET: Duration = Duration::from_millis(50);
/// And it ends after this long whatever still arrives, so a background
/// process that never stops printing cannot hold its command open.
pub const DRAIN_MAX: Duration = Duration::from_secs(1);
/// How long output that waits for credit is kept after the exit before it is
/// dropped. A reader that takes nothing for this long is not coming back.
pub const CREDIT_PATIENCE: Duration = Duration::from_secs(30);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section here leaves its data whole, so a panic in one
    // thread is no reason to stop the others.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether `queued` bytes are more than a sender with `window` credit could
/// have sent by the rules.
pub fn overrun(queued: u64, window: u64) -> bool {
    queued > window.saturating_add(OVERRUN_SLACK)
}

// --- Credit ----------------------------------------------------------------

struct CreditState {
    available: u64,
    closed: bool,
}

/// Bytes one side may still send. The receiver grants, the sender takes.
pub struct Credit {
    state: Mutex<CreditState>,
    changed: Condvar,
}

impl Credit {
    pub fn new(initial: u64) -> Credit {
        Credit {
            state: Mutex::new(CreditState {
                available: initial,
                closed: false,
            }),
            changed: Condvar::new(),
        }
    }

    /// Takes up to `max` bytes of credit, waiting while there is none.
    /// Returns `None` once the credit is closed: nothing more may be sent.
    pub fn take(&self, max: u64) -> Option<u64> {
        let mut state = lock(&self.state);
        loop {
            if state.closed {
                return None;
            }
            if state.available > 0 {
                let taken = state.available.min(max);
                state.available -= taken;
                return Some(taken);
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub fn grant(&self, bytes: u64) {
        let mut state = lock(&self.state);
        // The peer chooses the number. A sum past the end of a u64 is as
        // good as no limit, and must not wrap around to a small one.
        state.available = state.available.saturating_add(bytes);
        self.changed.notify_all();
    }

    pub fn close(&self) {
        lock(&self.state).closed = true;
        self.changed.notify_all();
    }
}

/// Decides when the receiver of a stream grants more: once the bytes it has
/// consumed and not granted again reach a quarter of the window. Granting
/// per chunk would double the frames on the connection, and waiting for the
/// whole window would let the sender run dry.
pub struct Regrant {
    ungranted: u64,
    window: u64,
}

impl Regrant {
    pub fn new(window: u64) -> Regrant {
        Regrant {
            ungranted: 0,
            window,
        }
    }

    /// Counts `bytes` as consumed. Returns the grant to send now, if one is
    /// due.
    pub fn consumed(&mut self, bytes: u64) -> Option<u64> {
        self.ungranted = self.ungranted.saturating_add(bytes);
        if self.ungranted == 0 || self.ungranted < self.window / 4 {
            return None;
        }
        Some(std::mem::take(&mut self.ungranted))
    }
}

// --- A command's stdin -----------------------------------------------------

pub struct Chunk {
    pub data: Vec<u8>,
    /// Close the command's stdin after `data`.
    pub eof: bool,
}

/// The sender put more on the stream than it was granted.
#[derive(Debug, PartialEq, Eq)]
pub struct Overrun;

struct QueueState {
    chunks: VecDeque<Chunk>,
    queued: u64,
    ended: bool,
    closed: bool,
}

/// Stdin on its way to a command. The connection's reader puts chunks in and
/// never waits. A thread of the command takes them out and may wait as long
/// as the command takes to read.
pub struct Queue {
    state: Mutex<QueueState>,
    changed: Condvar,
    window: u64,
}

impl Queue {
    pub fn new(window: u64) -> Queue {
        Queue {
            state: Mutex::new(QueueState {
                chunks: VecDeque::new(),
                queued: 0,
                ended: false,
                closed: false,
            }),
            changed: Condvar::new(),
            window,
        }
    }

    /// Adds a chunk. Fails, and keeps nothing, when the sender is further
    /// past its credit than any honest sender can be. Without that bound a
    /// shim could make the agent hold any amount of memory.
    pub fn push(&self, data: Vec<u8>, eof: bool) -> Result<(), Overrun> {
        let mut state = lock(&self.state);
        // After the end of stdin, or of the command, there is nowhere for
        // more to go.
        if state.ended || state.closed {
            return Ok(());
        }
        let queued = state.queued + data.len() as u64;
        if overrun(queued, self.window) {
            return Err(Overrun);
        }
        state.queued = queued;
        state.ended = eof;
        state.chunks.push_back(Chunk { data, eof });
        self.changed.notify_all();
        Ok(())
    }

    /// Takes the next chunk, waiting for one. Returns `None` once the queue
    /// is closed, whatever it still holds.
    pub fn pop(&self) -> Option<Chunk> {
        let mut state = lock(&self.state);
        loop {
            if state.closed {
                return None;
            }
            if let Some(chunk) = state.chunks.pop_front() {
                state.queued -= chunk.data.len() as u64;
                return Some(chunk);
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.chunks.clear();
        state.queued = 0;
        self.changed.notify_all();
    }
}

// --- The connection's writer -----------------------------------------------

/// The writing half of the connection to the shim, shared by every thread
/// that sends.
///
/// A write that fails means the connection is gone. The first failure calls
/// `on_break`, which in the agent wakes the reading thread so that it runs
/// the shutdown, and every later frame is dropped without a second attempt.
pub struct Link<W> {
    writer: Mutex<W>,
    broken: AtomicBool,
    on_break: Box<dyn Fn() + Send + Sync>,
}

impl<W: Write> Link<W> {
    pub fn new(writer: W, on_break: impl Fn() + Send + Sync + 'static) -> Link<W> {
        Link {
            writer: Mutex::new(writer),
            broken: AtomicBool::new(false),
            on_break: Box::new(on_break),
        }
    }

    fn write(&self, writer: &mut W, frame: &Frame) -> bool {
        if self.broken.load(Ordering::SeqCst) {
            return false;
        }
        match write_frame(writer, frame) {
            Ok(()) => true,
            Err(err) => {
                eprintln!("enclo-agent: writing to the shim failed: {err}");
                self.broken.store(true, Ordering::SeqCst);
                (self.on_break)();
                false
            }
        }
    }

    /// Sends a frame that belongs to no command. Returns whether it went
    /// out.
    pub fn send(&self, frame: &Frame) -> bool {
        let mut writer = lock(&self.writer);
        self.write(&mut writer, frame)
    }

    /// Sends a frame of a command, unless that command's stream has ended.
    /// The check and the write happen under one hold of the writer, which is
    /// what makes the exit frame the last one on its stream.
    pub fn send_on(&self, output: &Output, frame: &Frame) -> bool {
        let mut writer = lock(&self.writer);
        if output.is_detached() {
            return false;
        }
        self.write(&mut writer, frame)
    }

    /// Ends a command's stream: marks it detached and sends its exit frame
    /// under one hold of the writer, so no frame of that stream can follow.
    /// `before` runs under the same hold, just ahead of the write. Does
    /// nothing when the stream was ended before.
    pub fn finish(&self, output: &Output, exit: &Frame, before: impl FnOnce()) {
        let mut writer = lock(&self.writer);
        if output.detached.swap(true, Ordering::SeqCst) {
            return;
        }
        before();
        self.write(&mut writer, exit);
    }

    /// Sends a frame if the writer comes free within `patience`. A thread
    /// stuck in a write to a shim that stopped reading holds the writer for
    /// good, and the power-off must not wait behind it.
    pub fn send_within(&self, frame: &Frame, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        loop {
            match self.writer.try_lock() {
                Ok(mut writer) => return self.write(&mut writer, frame),
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    return self.write(&mut poisoned.into_inner(), frame);
                }
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

// --- A command's output ----------------------------------------------------

struct Drain {
    /// Pumps that have not reached the end of their pipe.
    open: u8,
    /// Pumps that hold a chunk they have read and not sent yet.
    in_flight: u8,
    /// Pumps that wait for credit before they can send.
    starved: u8,
    /// When a chunk last went out.
    last_output: Instant,
}

/// What the two pumps of a command and its finisher share.
pub struct Output {
    stream: u32,
    /// Set, under the writer, when the exit frame is sent. From then on the
    /// pumps read and throw away.
    detached: AtomicBool,
    drain: Mutex<Drain>,
    changed: Condvar,
}

impl Output {
    /// For a command with `pumps` output pipes.
    pub fn new(stream: u32, pumps: u8) -> Output {
        Output {
            stream,
            detached: AtomicBool::new(false),
            drain: Mutex::new(Drain {
                open: pumps,
                in_flight: 0,
                starved: 0,
                last_output: Instant::now(),
            }),
            changed: Condvar::new(),
        }
    }

    pub fn is_detached(&self) -> bool {
        self.detached.load(Ordering::SeqCst)
    }

    fn update(&self, change: impl FnOnce(&mut Drain)) {
        change(&mut lock(&self.drain));
        self.changed.notify_all();
    }

    /// Waits, once the command's first process has exited, until its output
    /// is all sent or has gone quiet. Called by the finisher just before it
    /// sends the exit frame.
    ///
    /// A command ends when its first process does, not when its pipes
    /// close: a background process it left behind may hold them for hours.
    /// What that first process wrote is in the pipe by the time it exits, so
    /// a short quiet spell means it has all been read. Output that waits
    /// for credit is not quiet, it is held up by the reader, and the clock
    /// stops for it. Otherwise a slow reader would lose the end of a file.
    pub fn settle(&self, credit: Option<&Credit>) {
        let exited = Instant::now();
        let mut counted = Duration::ZERO;
        let mut starved_since: Option<Instant> = None;
        let mut drain = lock(&self.drain);
        loop {
            if drain.open == 0 {
                return;
            }
            let wait = if drain.starved > 0 {
                let since = *starved_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= CREDIT_PATIENCE {
                    // The pump wakes, drops what it holds, and from here on
                    // the stream is judged like any other.
                    if let Some(credit) = credit {
                        credit.close();
                    }
                }
                Duration::from_millis(200)
            } else {
                starved_since = None;
                let left = DRAIN_MAX.saturating_sub(counted);
                if left.is_zero() {
                    return;
                }
                if drain.in_flight == 0 {
                    let quiet = drain.last_output.max(exited).elapsed();
                    if quiet >= QUIET {
                        return;
                    }
                    (QUIET - quiet).min(left)
                } else {
                    left
                }
            };
            let counting = drain.starved == 0;
            let before = Instant::now();
            drain = self
                .changed
                .wait_timeout(drain, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
            if counting {
                counted += before.elapsed();
            }
        }
    }
}

/// Copies one output pipe of a command to the shim until the pipe closes.
///
/// It never stops reading. Once the stream has ended, or the connection is
/// gone, it throws away what it reads, so a process that still holds the
/// pipe is neither blocked nor killed by SIGPIPE. With `credit` it sends no
/// more than the shim allowed.
pub fn pump<W: Write>(
    link: &Link<W>,
    output: &Output,
    fd: u32,
    mut source: impl Read,
    credit: Option<&Credit>,
) {
    let mut buf = vec![0u8; MAX_OUTPUT_CHUNK];
    loop {
        let n = match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // A pipe has no other error worth telling apart from its end.
            Err(_) => break,
        };
        if output.is_detached() {
            continue;
        }
        output.update(|drain| drain.in_flight += 1);
        let mut sent = 0;
        while sent < n {
            let allowed = match credit {
                None => n - sent,
                Some(credit) => {
                    output.update(|drain| drain.starved += 1);
                    let taken = credit.take((n - sent) as u64);
                    output.update(|drain| drain.starved -= 1);
                    match taken {
                        Some(taken) => taken as usize,
                        // Closed: the rest of this stream goes nowhere.
                        None => break,
                    }
                }
            };
            let frame = Frame::on(
                output.stream,
                Body::ExecOutput(ExecOutput {
                    fd,
                    data: buf[sent..sent + allowed].to_vec(),
                }),
            );
            if !link.send_on(output, &frame) {
                break;
            }
            sent += allowed;
        }
        output.update(|drain| {
            drain.in_flight -= 1;
            drain.last_output = Instant::now();
        });
    }
    output.update(|drain| drain.open -= 1);
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use enclo_proto::{ExecExit, read_frame};

    use super::*;

    /// A writer the test can read back while other threads still write.
    #[derive(Clone, Default)]
    struct Wire(Arc<Mutex<Vec<u8>>>);

    impl Write for Wire {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Wire {
        fn frames(&self) -> Vec<Frame> {
            let bytes = self.0.lock().unwrap().clone();
            let mut rest = bytes.as_slice();
            let mut frames = Vec::new();
            while let Some(frame) = read_frame(&mut rest).unwrap() {
                frames.push(frame);
            }
            frames
        }
    }

    fn exit(stream: u32) -> Frame {
        Frame::on(stream, Body::ExecExit(ExecExit::default()))
    }

    fn output_of(frames: &[Frame], fd: u32) -> Vec<u8> {
        frames
            .iter()
            .filter_map(|frame| match &frame.body {
                Some(Body::ExecOutput(output)) if output.fd == fd => Some(output.data.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    #[test]
    fn credit_blocks_at_zero_and_wakes_on_a_grant() {
        let credit = Arc::new(Credit::new(10));
        assert_eq!(credit.take(4), Some(4));
        assert_eq!(credit.take(100), Some(6));

        let taker = {
            let credit = Arc::clone(&credit);
            thread::spawn(move || credit.take(100))
        };
        thread::sleep(Duration::from_millis(50));
        assert!(!taker.is_finished(), "took credit that was not there");
        credit.grant(7);
        assert_eq!(taker.join().unwrap(), Some(7));
    }

    #[test]
    fn credit_wakes_on_close_and_stays_closed() {
        let credit = Arc::new(Credit::new(0));
        let taker = {
            let credit = Arc::clone(&credit);
            thread::spawn(move || credit.take(1))
        };
        thread::sleep(Duration::from_millis(50));
        assert!(!taker.is_finished());
        credit.close();
        assert_eq!(taker.join().unwrap(), None);
        // A grant that arrives late opens nothing again.
        credit.grant(5);
        assert_eq!(credit.take(1), None);
    }

    #[test]
    fn a_grant_too_large_to_add_is_no_limit_and_not_a_small_one() {
        let credit = Credit::new(u64::MAX - 1);
        credit.grant(u64::MAX);
        assert_eq!(credit.take(u64::MAX), Some(u64::MAX));
    }

    #[test]
    fn a_regrant_is_due_at_a_quarter_of_the_window() {
        let mut regrant = Regrant::new(1000);
        assert_eq!(regrant.consumed(100), None);
        assert_eq!(regrant.consumed(149), None);
        // 250 consumed: the grant covers all of it and the count restarts.
        assert_eq!(regrant.consumed(1), Some(250));
        assert_eq!(regrant.consumed(249), None);
        assert_eq!(regrant.consumed(500), Some(749));
        assert_eq!(regrant.consumed(0), None);
    }

    #[test]
    fn a_sender_past_its_credit_is_found_out() {
        assert!(!overrun(1000, 1000));
        assert!(!overrun(1000 + OVERRUN_SLACK, 1000));
        assert!(overrun(1001 + OVERRUN_SLACK, 1000));

        let queue = Queue::new(1000);
        queue.push(vec![0; 1000], false).unwrap();
        queue.push(vec![0; OVERRUN_SLACK as usize], false).unwrap();
        assert_eq!(queue.push(vec![0; 1], false), Err(Overrun));
        // What the command has read no longer counts against the sender.
        assert_eq!(queue.pop().unwrap().data.len(), 1000);
        queue.push(vec![0; 1000], false).unwrap();
    }

    #[test]
    fn stdin_comes_out_in_order_and_ends_where_the_sender_said() {
        let queue = Arc::new(Queue::new(1000));
        queue.push(b"one".to_vec(), false).unwrap();
        queue.push(b"two".to_vec(), true).unwrap();
        // Whatever follows the end is dropped, not queued.
        queue.push(b"three".to_vec(), false).unwrap();

        let first = queue.pop().unwrap();
        assert_eq!((first.data.as_slice(), first.eof), (&b"one"[..], false));
        let second = queue.pop().unwrap();
        assert_eq!((second.data.as_slice(), second.eof), (&b"two"[..], true));

        let waiter = {
            let queue = Arc::clone(&queue);
            thread::spawn(move || queue.pop().is_none())
        };
        thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished(), "popped a chunk that was dropped");
        queue.close();
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn no_output_frame_follows_the_exit_frame() {
        let wire = Wire::default();
        let link = Arc::new(Link::new(wire.clone(), || {}));
        let output = Arc::new(Output::new(4, 2));

        // Stdout belongs to a process that outlives the command: it keeps
        // the pipe and keeps writing. Stderr closes with the command.
        let (mut held_by_a_job, stdout) = UnixStream::pair().unwrap();
        let (mut stderr_end, stderr) = UnixStream::pair().unwrap();
        let pumps = [(1, stdout), (2, stderr)].map(|(fd, source)| {
            let (link, output) = (Arc::clone(&link), Arc::clone(&output));
            thread::spawn(move || pump(&link, &output, fd, source, None))
        });

        held_by_a_job.write_all(b"before the exit\n").unwrap();
        stderr_end.write_all(b"a warning\n").unwrap();
        drop(stderr_end);

        // The finisher: the command's first process has just exited.
        let started = Instant::now();
        output.settle(None);
        let settled = started.elapsed();
        let mut removed = false;
        link.finish(&output, &exit(4), || removed = true);
        assert!(removed);
        assert!(
            settled >= QUIET,
            "ended after {settled:?}, before it was quiet"
        );
        assert!(settled < DRAIN_MAX, "took {settled:?} for a quiet stream");

        // The job writes far more than a socket holds. Every byte is read
        // and thrown away, so it is never blocked and never sees a closed
        // pipe.
        let late = vec![b'x'; 4 * 1024 * 1024];
        held_by_a_job.write_all(&late).unwrap();
        held_by_a_job.write_all(b"after the exit\n").unwrap();
        drop(held_by_a_job);
        for pump in pumps {
            pump.join().unwrap();
        }

        let frames = wire.frames();
        assert_eq!(frames.last(), Some(&exit(4)));
        assert_eq!(frames.iter().filter(|frame| **frame == exit(4)).count(), 1);
        assert_eq!(output_of(&frames, 1), b"before the exit\n");
        assert_eq!(output_of(&frames, 2), b"a warning\n");

        // A second finish, as after a failed start, sends nothing more.
        link.finish(&output, &exit(4), || panic!("the stream ended twice"));
        assert_eq!(wire.frames().len(), frames.len());
    }

    #[test]
    fn a_command_whose_pipes_close_ends_without_waiting() {
        let wire = Wire::default();
        let link = Arc::new(Link::new(wire.clone(), || {}));
        let output = Arc::new(Output::new(1, 2));
        let (mut out_end, stdout) = UnixStream::pair().unwrap();
        let (err_end, stderr) = UnixStream::pair().unwrap();
        let pumps = [(1, stdout), (2, stderr)].map(|(fd, source)| {
            let (link, output) = (Arc::clone(&link), Arc::clone(&output));
            thread::spawn(move || pump(&link, &output, fd, source, None))
        });
        // More than a socket holds, so the pump is still at work on it when
        // the command exits.
        out_end.write_all(&vec![b'y'; 300_000]).unwrap();
        out_end.write_all(b"the last line\n").unwrap();
        drop((out_end, err_end));

        let started = Instant::now();
        output.settle(None);
        link.finish(&output, &exit(1), || {});
        // Both pipes reached their end, so there was nothing to wait out.
        assert!(started.elapsed() < DRAIN_MAX);
        for pump in pumps {
            pump.join().unwrap();
        }
        let frames = wire.frames();
        assert_eq!(frames.last(), Some(&exit(1)));
        assert!(output_of(&frames, 1).ends_with(b"the last line\n"));
    }

    #[test]
    fn a_process_that_never_stops_printing_holds_its_command_for_a_second() {
        let wire = Wire::default();
        let link = Arc::new(Link::new(wire.clone(), || {}));
        let output = Arc::new(Output::new(2, 2));
        let (mut noisy, stdout) = UnixStream::pair().unwrap();
        let (err_end, stderr) = UnixStream::pair().unwrap();
        drop(err_end);
        let pumps = [(1, stdout), (2, stderr)].map(|(fd, source)| {
            let (link, output) = (Arc::clone(&link), Arc::clone(&output));
            thread::spawn(move || pump(&link, &output, fd, source, None))
        });
        let stop = Arc::new(AtomicBool::new(false));
        let printer = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                // A line every millisecond. Every 10 ms was not enough on a
                // busy macOS runner, where one late wakeup left a gap of
                // QUIET and settle rightly let go before DRAIN_MAX. Now it
                // takes fifty missed wakeups in a row.
                while !stop.load(Ordering::SeqCst) {
                    noisy.write_all(b"tick\n").unwrap();
                    thread::sleep(Duration::from_millis(1));
                }
            })
        };
        // The output has to be flowing before settle starts listening. On a
        // slow host the printer can take longer than QUIET to write its
        // first line, and settle then rightly calls the command quiet.
        let flowing = Instant::now();
        while output_of(&wire.frames(), 1).is_empty() {
            assert!(
                flowing.elapsed() < Duration::from_secs(5),
                "no output arrived"
            );
            thread::sleep(Duration::from_millis(1));
        }

        let started = Instant::now();
        output.settle(None);
        let settled = started.elapsed();
        link.finish(&output, &exit(2), || {});
        assert!(settled >= DRAIN_MAX, "gave up after {settled:?}");
        assert!(settled < DRAIN_MAX * 3, "took {settled:?}");

        stop.store(true, Ordering::SeqCst);
        printer.join().unwrap();
        for pump in pumps {
            pump.join().unwrap();
        }
        assert_eq!(wire.frames().last(), Some(&exit(2)));
    }

    #[test]
    fn output_that_waits_for_credit_is_sent_before_the_exit() {
        let wire = Wire::default();
        let link = Arc::new(Link::new(wire.clone(), || {}));
        let output = Arc::new(Output::new(3, 2));
        let credit = Arc::new(Credit::new(4));
        let (mut out_end, stdout) = UnixStream::pair().unwrap();
        let (err_end, stderr) = UnixStream::pair().unwrap();
        out_end.write_all(b"0123456789").unwrap();
        drop((out_end, err_end));
        let limited = {
            let (link, output, credit) =
                (Arc::clone(&link), Arc::clone(&output), Arc::clone(&credit));
            thread::spawn(move || pump(&link, &output, 1, stdout, Some(&credit)))
        };
        let free = {
            let (link, output) = (Arc::clone(&link), Arc::clone(&output));
            thread::spawn(move || pump(&link, &output, 2, stderr, None))
        };

        let finisher = {
            let (link, output, credit) =
                (Arc::clone(&link), Arc::clone(&output), Arc::clone(&credit));
            thread::spawn(move || {
                output.settle(Some(&credit));
                link.finish(&output, &exit(3), || {});
            })
        };
        // Well past the quiet spell and the one second bound: the reader on
        // the other side is slow, and the stream waits for it.
        thread::sleep(DRAIN_MAX + Duration::from_millis(300));
        assert!(!finisher.is_finished(), "the end of the output was cut off");
        assert_eq!(output_of(&wire.frames(), 1), b"0123");
        credit.grant(3);
        credit.grant(100);
        finisher.join().unwrap();
        limited.join().unwrap();
        free.join().unwrap();

        let frames = wire.frames();
        assert_eq!(output_of(&frames, 1), b"0123456789");
        assert_eq!(frames.last(), Some(&exit(3)));
    }

    #[test]
    fn closed_credit_drops_the_output_and_lets_the_stream_end() {
        let wire = Wire::default();
        let link = Arc::new(Link::new(wire.clone(), || {}));
        let output = Arc::new(Output::new(3, 1));
        let credit = Arc::new(Credit::new(2));
        let (mut out_end, stdout) = UnixStream::pair().unwrap();
        out_end.write_all(b"abcdef").unwrap();
        let limited = {
            let (link, output, credit) =
                (Arc::clone(&link), Arc::clone(&output), Arc::clone(&credit));
            thread::spawn(move || pump(&link, &output, 1, stdout, Some(&credit)))
        };
        thread::sleep(Duration::from_millis(50));
        // What a shutdown does to every stream that waits for its reader.
        credit.close();
        let started = Instant::now();
        output.settle(Some(&credit));
        assert!(started.elapsed() < DRAIN_MAX);
        // The pipe is still read, so its writer is not blocked.
        out_end.write_all(&vec![b'z'; 1024 * 1024]).unwrap();
        drop(out_end);
        limited.join().unwrap();
        assert_eq!(output_of(&wire.frames(), 1), b"ab");
    }

    /// A writer that fails every time.
    struct Dead;

    impl Write for Dead {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_broken_connection_is_reported_once_and_the_pipe_is_still_drained() {
        let breaks = Arc::new(AtomicUsize::new(0));
        let link = {
            let breaks = Arc::clone(&breaks);
            Arc::new(Link::new(Dead, move || {
                breaks.fetch_add(1, Ordering::SeqCst);
            }))
        };
        let output = Arc::new(Output::new(1, 1));
        let (mut out_end, stdout) = UnixStream::pair().unwrap();
        let pumping = {
            let (link, output) = (Arc::clone(&link), Arc::clone(&output));
            thread::spawn(move || pump(&link, &output, 1, stdout, None))
        };
        out_end.write_all(&vec![b'q'; 2 * 1024 * 1024]).unwrap();
        drop(out_end);
        pumping.join().unwrap();

        assert!(!link.send(&exit(0)));
        link.finish(&output, &exit(1), || {});
        assert_eq!(breaks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_writer_held_by_a_stuck_thread_does_not_hold_up_the_last_frame() {
        let wire = Wire::default();
        let link = Arc::new(Link::new(wire.clone(), || {}));
        let holder = {
            let link = Arc::clone(&link);
            thread::spawn(move || {
                let _held = lock(&link.writer);
                thread::sleep(Duration::from_millis(300));
            })
        };
        thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        assert!(!link.send_within(&exit(0), Duration::from_millis(50)));
        assert!(started.elapsed() < Duration::from_millis(250));
        holder.join().unwrap();
        assert!(link.send_within(&exit(0), Duration::from_millis(50)));
        assert_eq!(wire.frames(), vec![exit(0)]);
    }
}
