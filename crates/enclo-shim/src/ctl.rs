//! The control socket of a serving supervisor, `run/ctl.sock`.
//!
//! One thread, `ctl-accept`, takes connections, and each gets a thread of
//! its own for its one operation. The socket is the only way in: it is
//! inside the sandbox's private directory, its mode is 0600, and a peer
//! whose user is not this process's own is turned away before it says a
//! word. The guest cannot reach it at all, since the VM's only way out is
//! the vsock port that libkrun maps to `agent.sock`.
//!
//! A connection's request is its first frame, and the reply its first
//! frame back. What follows depends on the operation: the exit event of an
//! exec the client stays for, the bytes of a stream, or a freeze that lasts
//! as long as the connection. See `enclo-ctl` for the frames and the shapes.

use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use enclo_ctl::{
    CHANNEL_STDIN, CHANNEL_STDOUT, Code, DATA_CHUNK, Event, ExecReply, Failure, Frame, FreezeReply,
    KillReply, Reason, Request, StreamReply, ThawReply, WaitReply, files, ok_reply, parse_request,
    read_frame, write_data, write_json,
};
use serde_json::Value;

use crate::jobs::{ABANDONED_GRACE, Ask, Job, Jobs, StreamIo};
use crate::mux::{Mux, Out, wait_until};

/// The most connections open at once. The next one is told so and closed.
pub const MAX_CONNECTIONS: usize = 64;

/// The longest freeze a client may ask for.
pub const MAX_FREEZE_MS: u64 = 120_000;

/// How long a client has to send its request.
const REQUEST_PATIENCE: Duration = Duration::from_secs(10);

/// How long a write to a stream's client may block before the client is
/// taken for gone.
const CLIENT_WRITE_PATIENCE: Duration = Duration::from_secs(30);

/// How often a thread that waits for a job looks at whether its client is
/// still there.
const CLIENT_POLL: Duration = Duration::from_millis(200);

/// How much stdout a stream's client takes before the agent is granted as
/// much again. A quarter of the window, as the agent does for stdin.
const GRANT_AT: u64 = enclo_proto::STREAM_WINDOW / 4;

/// Binds the control socket in `dir`, by the name alone when `dir` is the
/// working directory, and makes it private.
pub fn bind(dir: &Path) -> Result<UnixListener> {
    let path = dir.join(files::CTL_SOCKET);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("removing a stale control socket"),
    }
    let listener = UnixListener::bind(&path).context("binding the control socket")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .context("making the control socket private")?;
    Ok(listener)
}

/// Starts `ctl-accept`.
pub fn start(listener: UnixListener, jobs: Arc<Jobs>) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("ctl-accept".to_owned())
        .spawn(move || accept_all(&listener, &jobs))
}

/// This process's user, which is the only one let in.
fn our_uid() -> u32 {
    // SAFETY: geteuid takes nothing and cannot fail.
    unsafe { libc::geteuid() }
}

/// The user at the other end of a Unix socket.
#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid writes the two ids and keeps no pointer.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

/// The user at the other end of a Unix socket.
#[cfg(not(target_os = "macos"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    // SAFETY: `ucred` is a plain C struct, and all-zero bytes are a valid
    // value of it.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes to `cred` and keeps no
    // pointer.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

/// Whether a peer may talk to this supervisor: only its own user, and not
/// one whose user cannot be told.
pub fn admit(peer: io::Result<u32>, ours: u32) -> bool {
    matches!(peer, Ok(uid) if uid == ours)
}

/// One of the [`MAX_CONNECTIONS`] places. It is given back when it is
/// dropped, which happens when its connection's thread ends and also when
/// that thread never started.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(open: &Arc<AtomicUsize>, max: usize) -> Option<Slot> {
        if open.fetch_add(1, Ordering::SeqCst) >= max {
            open.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Slot(Arc::clone(open)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_all(listener: &UnixListener, jobs: &Arc<Jobs>) {
    let open = Arc::new(AtomicUsize::new(0));
    let ours = our_uid();
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                // Out of descriptors, most likely. Connections end, and
                // their descriptors come back.
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if !admit(peer_uid(&stream), ours) {
            continue;
        }
        let Some(slot) = Slot::take(&open, MAX_CONNECTIONS) else {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let refusal = Failure::new(
                Code::QuotaExceeded,
                format!("{MAX_CONNECTIONS} connections to this sandbox are open already"),
            );
            let _ = write_json(&mut &stream, &refusal.reply());
            continue;
        };
        let jobs = Arc::clone(jobs);
        let spawned = thread::Builder::new()
            .name("ctl".to_owned())
            .spawn(move || {
                let _slot = slot;
                handle(stream, &jobs);
            });
        if spawned.is_err() {
            // The closure was dropped unrun, and its slot with it. Threads
            // end, and a later connection may get one.
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn reply(stream: &UnixStream, value: &Value) -> io::Result<()> {
    write_json(&mut &*stream, value)
}

fn refuse(stream: &UnixStream, failure: &Failure) {
    let _ = reply(stream, &failure.reply());
}

/// One connection, from its request to its end.
fn handle(stream: UnixStream, jobs: &Arc<Jobs>) {
    let _ = stream.set_read_timeout(Some(REQUEST_PATIENCE));
    let request = match read_frame(&mut &stream) {
        Ok(Frame::Json(value)) => value,
        Ok(Frame::Data { .. }) => {
            refuse(
                &stream,
                &Failure::new(Code::InvalidArgument, "a connection starts with a request"),
            );
            return;
        }
        Ok(Frame::Eof) | Err(_) => return,
    };
    let _ = stream.set_read_timeout(None);
    let request = match parse_request(request) {
        Ok(request) => request,
        Err(failure) => return refuse(&stream, &failure),
    };
    match request {
        Request::Status {} => {
            let _ = reply(&stream, &ok_reply(&jobs.status()));
        }
        Request::Exec(exec) => match jobs.submit(exec) {
            Ok((job, boot_ms)) => {
                let answer = ExecReply {
                    exec: job.exec,
                    boot_ms,
                };
                if reply(&stream, &ok_reply(&answer)).is_ok() {
                    follow(&stream, &job);
                }
            }
            Err(failure) => refuse(&stream, &failure),
        },
        Request::Wait { exec, block } => {
            if let Err(failure) = jobs.booted() {
                return refuse(&stream, &failure);
            }
            let job = jobs.job(exec);
            let answer = WaitReply {
                running: job.is_some(),
            };
            if reply(&stream, &ok_reply(&answer)).is_ok()
                && block
                && let Some(job) = job
            {
                follow(&stream, &job);
            }
        }
        Request::Kill(kill) => {
            let grace = Duration::from_millis(kill.grace_ms);
            let ask = Ask {
                signal: kill.signal,
                grace,
            };
            match jobs.kill(kill.exec, ask) {
                Ok(targets) => {
                    let _ = reply(&stream, &ok_reply(&killed(&targets, grace)));
                }
                Err(failure) => refuse(&stream, &failure),
            }
        }
        Request::Stream(request) => match jobs.submit_stream(request) {
            Ok(io) => {
                let answer = StreamReply { exec: io.job.exec };
                if reply(&stream, &ok_reply(&answer)).is_ok() {
                    bridge(stream, &io, jobs);
                } else {
                    io.job.request_kill(Ask {
                        signal: libc::SIGTERM,
                        grace: ABANDONED_GRACE,
                    });
                }
            }
            Err(failure) => refuse(&stream, &failure),
        },
        Request::Freeze { timeout_ms } => freeze(&stream, jobs, timeout_ms),
        Request::Deadline { expires_at_unix } => {
            jobs.set_deadline(expires_at_unix);
            let _ = reply(&stream, &ok_reply(&serde_json::json!({})));
        }
        Request::Thaw {} => refuse(
            &stream,
            &Failure::new(
                Code::InvalidArgument,
                "a thaw is sent on the connection that holds the freeze",
            ),
        ),
        Request::Shutdown(shutdown) => {
            let reason = shutdown.reason.unwrap_or(Reason::Stop);
            if shutdown.if_idle {
                if let Err(running) = jobs.request_shutdown_if_idle(reason, shutdown.grace_ms) {
                    let failure = Failure::new(
                        Code::Conflict,
                        format!(
                            "{running} command{} running in this sandbox",
                            if running == 1 { " is" } else { "s are" }
                        ),
                    );
                    refuse(&stream, &failure);
                    return;
                }
            }
            jobs.repliers.fetch_add(1, Ordering::SeqCst);
            jobs.request_shutdown(reason, shutdown.grace_ms);
            let answer = jobs.wait_reply();
            let _ = reply(&stream, &ok_reply(&answer));
            jobs.repliers.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Waits for the kill to show: every target ended, or five seconds past
/// the SIGKILL that follows the grace.
fn killed(targets: &[Arc<Job>], grace: Duration) -> KillReply {
    let deadline = Instant::now() + grace + Duration::from_secs(5);
    let mut ended = Vec::new();
    let mut pending = Vec::new();
    for job in targets {
        if job.wait_done(deadline).is_some() {
            ended.push(job.exec);
        } else {
            pending.push(job.exec);
        }
    }
    KillReply { ended, pending }
}

/// Whether the client hung up. A client that sent something more has not.
fn peer_closed(stream: &UnixStream) -> bool {
    let mut pollfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid entry, and the count says so.
    if unsafe { libc::poll(&mut pollfd, 1, 0) } <= 0 {
        return false;
    }
    let mut byte = 0u8;
    // SAFETY: recv writes at most one byte to `byte` and keeps no pointer.
    let peeked = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    peeked == 0 || (peeked < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock)
}

/// Whether the client can no longer read what is sent to it. A client
/// that only shut its own sending side still can, and is still waiting.
///
/// The two hosts tell it apart differently. On macOS `poll` reports a hang
/// up for both, but a write of nothing fails with EPIPE only when the peer
/// is gone. On Linux that write succeeds either way, and `poll` reports
/// POLLHUP only once both directions are shut.
#[cfg(target_os = "macos")]
fn hung_up(stream: &UnixStream) -> bool {
    // SAFETY: a send of no bytes reads nothing from the pointer. The
    // process ignores SIGPIPE, as Rust programs do, so a peer that is gone
    // gives EPIPE and no signal.
    let sent = unsafe {
        libc::send(
            stream.as_raw_fd(),
            [0u8; 1].as_ptr().cast(),
            0,
            libc::MSG_DONTWAIT,
        )
    };
    sent < 0
        && !matches!(
            io::Error::last_os_error().kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        )
}

/// Whether the client can no longer read what is sent to it. See the
/// macOS version for why there are two.
#[cfg(not(target_os = "macos"))]
fn hung_up(stream: &UnixStream) -> bool {
    let mut pollfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: one valid entry, and the count says so.
    let ready = unsafe { libc::poll(&mut pollfd, 1, 0) };
    ready > 0 && pollfd.revents & (libc::POLLHUP | libc::POLLERR) != 0
}

/// Waits for a job's record and sends it as the exit event, unless the
/// client goes first. Its going changes nothing for the job.
fn follow(stream: &UnixStream, job: &Job) {
    loop {
        if let Some(record) = job.wait_done(Instant::now() + CLIENT_POLL) {
            let _ = write_json(&mut &*stream, &Event::Exit { result: record });
            return;
        }
        if hung_up(stream) {
            return;
        }
    }
}

/// Holds a freeze for as long as the connection asks it to.
fn freeze(stream: &UnixStream, jobs: &Arc<Jobs>, timeout_ms: u64) {
    if timeout_ms == 0 || timeout_ms > MAX_FREEZE_MS {
        return refuse(
            stream,
            &Failure::new(
                Code::InvalidArgument,
                format!("a freeze lasts from 1 to {MAX_FREEZE_MS} ms"),
            ),
        );
    }
    let mux = match jobs.begin_freeze(Duration::from_millis(timeout_ms)) {
        Ok(mux) => mux,
        Err(failure) => return refuse(stream, &failure),
    };
    if let Err(e) = mux.freeze(timeout_ms as u32) {
        // A freeze whose answer did not come in time may still be carried
        // out. With nobody left to hold it, it is thawed now rather than at
        // the agent's own timeout.
        let _ = mux.thaw();
        jobs.end_freeze();
        return refuse(
            stream,
            &Failure::new(
                Code::Unavailable,
                format!("the disk could not be frozen: {e:#}"),
            ),
        );
    }
    if reply(stream, &ok_reply(&FreezeReply {})).is_err() {
        thaw(&mux, jobs);
        return;
    }
    loop {
        match read_frame(&mut &*stream) {
            Ok(Frame::Json(value)) if value.get("op").and_then(Value::as_str) == Some("thaw") => {
                let held = thaw(&mux, jobs);
                let _ = reply(stream, &ok_reply(&ThawReply { held }));
                return;
            }
            Ok(Frame::Json(_) | Frame::Data { .. }) => {}
            Ok(Frame::Eof) | Err(_) => {
                thaw(&mux, jobs);
                return;
            }
        }
    }
}

/// Thaws, unless the shutdown already did, and says whether the freeze
/// held to the end: neither its timeout nor a shutdown thawed it first.
fn thaw(mux: &Mux, jobs: &Jobs) -> bool {
    let thawed = if jobs.thawed_by_shutdown() {
        None
    } else {
        mux.thaw().ok()
    };
    let held = jobs.end_freeze();
    held && thawed.is_some_and(|state| !state.auto_thawed)
}

/// Moves a stream's bytes between its client and the guest until the
/// command ends and its exit event is sent.
fn bridge(stream: UnixStream, io: &StreamIo, jobs: &Arc<Jobs>) {
    let Some(mux) = jobs.mux() else {
        return;
    };
    let out = match stream.try_clone() {
        Ok(out) => out,
        Err(_) => {
            io.job.request_kill(Ask {
                signal: libc::SIGTERM,
                grace: ABANDONED_GRACE,
            });
            return;
        }
    };
    let _ = out.set_write_timeout(Some(CLIENT_WRITE_PATIENCE));
    let writer = {
        let (mux, job, route, stream_id) = (
            Arc::clone(&mux),
            Arc::clone(&io.job),
            Arc::clone(&io.route),
            io.stream,
        );
        thread::Builder::new()
            .name(format!("stream-out-{}", io.job.exec))
            .spawn(move || pump_out(&out, &mux, &job, &route, stream_id))
    };
    pump_in(&stream, &mux, io);
    match writer {
        Ok(writer) => {
            let _ = writer.join();
        }
        Err(_) => io.job.request_kill(Ask {
            signal: libc::SIGTERM,
            grace: ABANDONED_GRACE,
        }),
    }
}

/// The stream's stdout, from its queue to the client, with credit granted
/// back to the agent only as the client takes the bytes. A client that
/// stops taking them for [`CLIENT_WRITE_PATIENCE`] is dropped, and the
/// command is ended.
fn pump_out(out: &UnixStream, mux: &Mux, job: &Job, route: &crate::mux::Route, stream: u32) {
    let mut ungranted = 0u64;
    let mut client = true;
    loop {
        let chunk = {
            let mut state = route.lock();
            loop {
                if let Out::Queue(queue) = &mut state.stdout
                    && let Some(chunk) = queue.pop_front()
                {
                    break Some(chunk);
                }
                if state.exit.is_some() || state.ended {
                    break None;
                }
                // A command given up on has a record and will send nothing
                // more, its exit included.
                if job.done().is_some() {
                    break None;
                }
                state = wait_until(&route.changed, state, Instant::now() + CLIENT_POLL);
            }
        };
        let Some(chunk) = chunk else {
            break;
        };
        if client {
            for piece in chunk.chunks(DATA_CHUNK) {
                if write_data(&mut &*out, CHANNEL_STDOUT, piece).is_err() {
                    client = false;
                    job.request_kill(Ask {
                        signal: libc::SIGTERM,
                        grace: ABANDONED_GRACE,
                    });
                    break;
                }
            }
        }
        // Granted whether or not the client took it: a command that is
        // being ended must not be stuck waiting for credit meanwhile.
        ungranted += chunk.len() as u64;
        if ungranted >= GRANT_AT {
            let _ = mux.window(stream, route, ungranted);
            ungranted = 0;
        }
    }
    let record = loop {
        if let Some(record) = job.wait_done(Instant::now() + Duration::from_secs(3600)) {
            break record;
        }
    };
    if client {
        let _ = write_json(&mut &*out, &Event::Exit { result: record });
    }
    // Ends the read of the client's side as well.
    let _ = out.shutdown(std::net::Shutdown::Both);
}

/// The client's data frames to the stream's stdin, read only while the
/// agent has granted credit for them.
fn pump_in(stream: &UnixStream, mux: &Mux, io: &StreamIo) {
    let abandon = || {
        if io.job.done().is_none() {
            io.job.request_kill(Ask {
                signal: libc::SIGTERM,
                grace: ABANDONED_GRACE,
            });
        }
    };
    // Waits for credit. `None` when the command is over or the client left.
    let credit = || -> Option<u64> {
        loop {
            {
                let state = io.route.lock();
                if state.exit.is_some() || state.ended {
                    return None;
                }
                if state.stdin_credit > 0 {
                    return Some(state.stdin_credit);
                }
                let state = wait_until(&io.route.changed, state, Instant::now() + CLIENT_POLL);
                if state.stdin_credit > 0 {
                    return Some(state.stdin_credit);
                }
            }
            if peer_closed(stream) {
                abandon();
                return None;
            }
        }
    };
    let mut stdin_open = true;
    loop {
        if stdin_open && credit().is_none() {
            return;
        }
        match read_frame(&mut &*stream) {
            Ok(Frame::Data {
                channel: CHANNEL_STDIN,
                bytes,
            }) if stdin_open => {
                if bytes.is_empty() {
                    let _ = mux.stdin(io.stream, &[], true);
                    stdin_open = false;
                    continue;
                }
                let mut at = 0;
                while at < bytes.len() {
                    let Some(_) = credit() else {
                        return;
                    };
                    let n = {
                        let mut state = io.route.lock();
                        let n = (state.stdin_credit as usize).min(bytes.len() - at);
                        state.stdin_credit -= n as u64;
                        n
                    };
                    if n == 0 {
                        continue;
                    }
                    if mux.stdin(io.stream, &bytes[at..at + n], false).is_err() {
                        abandon();
                        return;
                    }
                    at += n;
                }
            }
            Ok(Frame::Json(_) | Frame::Data { .. }) => {}
            // After the end of stdin the client has nothing more to send,
            // and may shut its sending side while it reads the rest of the
            // output. That is not a client that left.
            Ok(Frame::Eof) if !stdin_open => {
                stay_while_reading(stream, io, abandon);
                return;
            }
            Ok(Frame::Eof) | Err(_) => {
                abandon();
                return;
            }
        }
    }
}

/// Waits for a stream's command to end while its client, which has shut
/// its sending side, still reads. A client that goes away altogether is
/// abandoned as before.
fn stay_while_reading(stream: &UnixStream, io: &StreamIo, abandon: impl Fn()) {
    loop {
        {
            let state = io.route.lock();
            if state.exit.is_some() || state.ended {
                return;
            }
            let state = wait_until(&io.route.changed, state, Instant::now() + CLIENT_POLL);
            if state.exit.is_some() || state.ended {
                return;
            }
        }
        // A command given up on has a record and no exit.
        if io.job.done().is_some() {
            return;
        }
        if hung_up(stream) {
            abandon();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_with_another_uid_or_none_is_refused() {
        assert!(admit(Ok(501), 501));
        assert!(!admit(Ok(0), 501));
        assert!(!admit(Ok(502), 501));
        assert!(!admit(Err(io::Error::other("no credentials")), 501));
    }

    #[test]
    fn the_peer_of_a_socket_pair_is_this_user() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        assert_eq!(peer_uid(&ours).unwrap(), our_uid());
    }

    #[test]
    fn a_closed_peer_is_told_from_a_quiet_one_and_from_one_that_wrote() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        assert!(!peer_closed(&ours));
        write_json(&mut &theirs, &serde_json::json!({"op": "thaw"})).unwrap();
        assert!(!peer_closed(&ours));
        drop(theirs);
        // Data that was sent before the hangup is still there to read.
        assert!(!peer_closed(&ours));
        let _ = read_frame(&mut &ours).unwrap();
        assert!(peer_closed(&ours));
    }

    #[test]
    fn a_peer_that_only_shut_its_sending_side_has_not_hung_up() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        assert!(!hung_up(&ours));
        theirs.shutdown(std::net::Shutdown::Write).unwrap();
        // It reads as the end of the stream, and the peer still listens.
        assert!(peer_closed(&ours));
        assert!(!hung_up(&ours));
        drop(theirs);
        assert!(hung_up(&ours));
    }

    #[test]
    fn a_slot_comes_back_even_when_its_thread_never_ran() {
        let open = Arc::new(AtomicUsize::new(0));
        let first = Slot::take(&open, 2).unwrap();
        let second = Slot::take(&open, 2).unwrap();
        assert!(Slot::take(&open, 2).is_none());
        assert_eq!(open.load(Ordering::SeqCst), 2);
        // A closure that owns its slot and is dropped unrun, as when a
        // thread cannot be started.
        let unrun = move || drop(second);
        drop(unrun);
        assert_eq!(open.load(Ordering::SeqCst), 1);
        assert!(Slot::take(&open, 2).is_some());
        drop(first);
        assert_eq!(open.load(Ordering::SeqCst), 0);
    }
}
