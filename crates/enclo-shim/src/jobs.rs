//! Commands, one at a time or many at once, over the multiplexer.
//!
//! [`run_command`] is one command from its start to its exit, with the
//! ladder that ends it when its time is up or it is asked to stop: SIGTERM
//! to its process group, SIGKILL after the grace, and after that a last wait
//! before the shim gives up on hearing from it. Both modes of the
//! supervisor run their commands through it: `run` the spec's list, one
//! after the other, and `serve` the jobs that come in over the control
//! socket, side by side.
//!
//! The rest of this file is the state of a supervisor that serves: its
//! phase, its jobs and what holds the VM up, all behind one mutex. Every
//! decision that depends on more than one of them is made under that mutex
//! in one go. An exec that is registered and the idle timer that looks for
//! an idle VM can therefore never both win, and a request that comes during
//! the shutdown is turned away rather than started under it.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use enclo_ctl::{
    Code, CommandRecord, EndedBy, ExecKind, ExecRecord, ExecRequest, Failure, Reason,
    RecordedCommand, RequestRecord, RunningExec, SHUT_DOWN_TEXT, ShutdownReply, Status,
    StatusReply, StreamRequest, files, summarize,
};
use enclo_proto::{ExecExit, ExecStart, STREAM_WINDOW, capability};

use crate::mux::{Mux, Out, Route, WRITE_DEADLINE, lock, wait_until};
use crate::session::{self, Sink, Target, shown_argv};
use crate::state;

/// How often a command's thread looks at whether it was asked to stop.
const ASK_POLL: Duration = Duration::from_millis(20);

/// How much of a stream's stderr is kept in its file.
pub const STREAM_STDERR_LIMIT: u64 = 64 * 1024;

/// How long a stream may run when its request names no time.
const STREAM_TIMEOUT: Duration = Duration::from_secs(3600);

/// How long a stream's command gets between SIGTERM and SIGKILL when its
/// client goes away.
pub const ABANDONED_GRACE: Duration = Duration::from_secs(2);

/// A deadline that stands for never: about thirty years.
const FAR_OFF: Duration = Duration::from_secs(1 << 30);

/// The waits of the ladder that ends a command.
#[derive(Clone, Copy, Debug)]
pub struct Ladder {
    /// Between SIGTERM and SIGKILL.
    pub kill_grace: Duration,
    /// After SIGKILL, before the command is given up on.
    pub give_up: Duration,
}

/// A request to end a command early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    pub signal: i32,
    /// Before SIGKILL follows, when `signal` is not SIGKILL already.
    pub grace: Duration,
}

/// What ended a command early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Timeout,
    Asked,
}

/// How one command went.
#[derive(Debug)]
pub struct Ran {
    /// The agent's word on how it ended. `None` when the shim gave up, or
    /// the link ended first.
    pub exit: Option<ExecExit>,
    pub why: Option<Why>,
    /// The agent took the start. When it did not, no signal was sent and
    /// there was no command to give up on.
    pub started: bool,
    /// The exit came once the power-off had begun.
    pub after_poweroff: bool,
    /// The link ended before the exit came.
    pub link_ended: bool,
    /// The guest sent more stdout than it had credit for.
    pub overrun: bool,
    pub host: Duration,
    pub stdout_seen: u64,
    pub stdout_truncated: bool,
    pub stderr_seen: u64,
    pub stderr_truncated: bool,
}

enum Stage {
    Running,
    Termed(Instant),
    Killed(Instant),
}

/// Runs one command on a route opened for it, until it exits, the link
/// ends, or the ladder runs out. `ask` is looked at while the command runs
/// and says whether it is to be ended.
///
/// A start that could not be written in time is a timeout with no signal:
/// the agent never took the frame, so there is nothing to end. A start that
/// failed otherwise is an error, and the link is going down.
pub fn run_command(
    mux: &Mux,
    stream: u32,
    route: &Route,
    start: ExecStart,
    timeout: Duration,
    ladder: &Ladder,
    ask: &mut dyn FnMut() -> Option<Ask>,
) -> io::Result<Ran> {
    let started = Instant::now();
    // A timeout too far off to count to is no timeout. The supervisor
    // aborts on a panic, so one request must never be able to cause one.
    let deadline = started
        .checked_add(timeout)
        .unwrap_or_else(|| started + FAR_OFF);
    let mut why = None;
    let mut started_in_guest = true;
    match mux.exec_start(stream, start, deadline.min(started + WRITE_DEADLINE)) {
        Ok(()) => {}
        Err(e) if session::timed_out(&e) => {
            why = Some(Why::Timeout);
            started_in_guest = false;
        }
        Err(e) => {
            mux.remove(stream);
            return Err(e);
        }
    }

    let mut stage = Stage::Running;
    // The ladder, for a command the agent took.
    if started_in_guest {
        loop {
            let mut state = route.lock();
            let until = match stage {
                Stage::Running => deadline,
                Stage::Termed(at) | Stage::Killed(at) => at,
            };
            if state.exit.is_none() && !state.ended {
                state = wait_until(&route.changed, state, until.min(Instant::now() + ASK_POLL));
            }
            if state.exit.is_some() || state.ended {
                break;
            }
            let overrun = state.overrun;
            drop(state);

            let now = Instant::now();
            match stage {
                Stage::Running => {
                    // A guest that broke the flow control loses the command at
                    // once: whatever it sends next has no place to go.
                    let asked = if overrun {
                        Some(Ask {
                            signal: libc::SIGKILL,
                            grace: Duration::ZERO,
                        })
                    } else {
                        ask()
                    };
                    if let Some(asked) = asked {
                        why = Some(Why::Asked);
                        // A signal that cannot be sent leaves the ladder to run
                        // its course. The give-up at its end still comes.
                        let _ = mux.signal(stream, asked.signal);
                        stage = if asked.signal == libc::SIGKILL {
                            Stage::Killed(now + ladder.give_up)
                        } else {
                            Stage::Termed(now + asked.grace)
                        };
                    } else if now >= deadline {
                        why = Some(Why::Timeout);
                        let _ = mux.signal(stream, libc::SIGTERM);
                        stage = Stage::Termed(now + ladder.kill_grace);
                    }
                }
                Stage::Termed(at) if now >= at => {
                    let _ = mux.signal(stream, libc::SIGKILL);
                    stage = Stage::Killed(now + ladder.give_up);
                }
                Stage::Killed(at) if now >= at => break,
                _ => {}
            }
        }
    }

    mux.remove(stream);
    let mut state = route.lock();
    let (stdout_seen, stdout_truncated) = match &state.stdout {
        Out::Sink(sink) => (sink.seen(), sink.truncated()),
        Out::Queue(_) => (state.stdout_seen, false),
    };
    Ok(Ran {
        exit: state.exit.clone(),
        why,
        started: started_in_guest,
        after_poweroff: state.exit_after_poweroff,
        link_ended: state.exit.is_none() && state.ended,
        overrun: std::mem::take(&mut state.overrun),
        host: started.elapsed(),
        stdout_seen,
        stdout_truncated,
        stderr_seen: state.stderr.seen(),
        stderr_truncated: state.stderr.truncated(),
    })
}

/// How a supervisor that serves is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The VM is on its way up. Requests that need it wait.
    Booting,
    /// The VM is up and takes commands.
    Serving,
    /// The shutdown has begun. Nothing new starts.
    Stopping,
    /// The VM is gone, or never came up.
    Gone,
}

/// A request to end the VM, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct End {
    pub reason: Reason,
    /// For the guest's processes, between SIGTERM and SIGKILL.
    pub grace_ms: u32,
}

/// What the supervisor knows of the VM once it is up.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub pid: u32,
    pub vm_pid: Option<u32>,
    pub started_unix_ms: u64,
    pub boot_ms: Option<f64>,
    pub agent_version: Option<String>,
    pub capabilities: Vec<String>,
}

/// The settings of a supervisor that serves, from its spec.
#[derive(Clone, Debug)]
pub struct Config {
    pub sandbox: String,
    pub execs_dir: PathBuf,
    pub used_file: PathBuf,
    pub max_execs: usize,
    pub keep_execs: usize,
    pub kill_grace: Duration,
    pub give_up: Duration,
    pub min_free_bytes: u64,
    /// Zero means the VM never stops for being idle.
    pub idle_timeout: Duration,
    /// A finished exec younger than this is never pruned.
    pub prune_age: Duration,
}

/// A freeze, and the connection that holds it.
#[derive(Debug)]
struct Freeze {
    /// When the agent thaws by itself.
    until: Instant,
    /// The timer saw `until` pass.
    expired: bool,
    /// The shutdown thawed it.
    by_shutdown: bool,
}

pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;
pub type FreeSpace = Box<dyn Fn() -> io::Result<u64> + Send + Sync>;

struct Inner {
    phase: Phase,
    boot_error: Option<String>,
    jobs: BTreeMap<u64, Arc<Job>>,
    /// Connections that keep the VM busy without a job of their own: a
    /// freeze.
    holds: usize,
    last_activity: Instant,
    next_exec: u64,
    /// The boot's figure, for the first job of this VM's life.
    boot_ms_unclaimed: Option<f64>,
    freeze: Option<Freeze>,
    end: Option<End>,
    reply: Option<ShutdownReply>,
    execs_total: u64,
    mux: Option<Arc<Mux>>,
    facts: Facts,
}

pub struct Jobs {
    pub config: Config,
    /// When the time to live runs out, in Unix seconds. Zero is never.
    deadline: AtomicU64,
    /// Connections waiting for the shutdown's reply. The supervisor gives
    /// them a moment to write it before the process ends.
    pub repliers: AtomicUsize,
    inner: Mutex<Inner>,
    changed: Condvar,
    clock: Clock,
    free_space: FreeSpace,
}

/// One exec or stream, from its acceptance to its record.
pub struct Job {
    pub exec: u64,
    pub kind: ExecKind,
    /// Cut as `request.json` cuts it.
    pub argv: Vec<String>,
    pub started_unix_ms: u64,
    pub timeout_secs: u64,
    ctl: Mutex<JobCtl>,
    changed: Condvar,
}

#[derive(Default)]
struct JobCtl {
    kill: Option<Ask>,
    asked: bool,
    done: Option<ExecRecord>,
}

impl Job {
    /// Asks the job's running command to end. The first ask counts.
    pub fn request_kill(&self, ask: Ask) {
        let mut ctl = lock(&self.ctl);
        if ctl.done.is_none() && !ctl.asked {
            ctl.asked = true;
            ctl.kill = Some(ask);
        }
    }

    fn take_kill(&self) -> Option<Ask> {
        lock(&self.ctl).kill.take()
    }

    fn finish(&self, record: ExecRecord) {
        lock(&self.ctl).done = Some(record);
        self.changed.notify_all();
    }

    pub fn done(&self) -> Option<ExecRecord> {
        lock(&self.ctl).done.clone()
    }

    /// Waits for the record until `until` at most.
    pub fn wait_done(&self, until: Instant) -> Option<ExecRecord> {
        let mut ctl = lock(&self.ctl);
        while ctl.done.is_none() && Instant::now() < until {
            ctl = wait_until(&self.changed, ctl, until);
        }
        ctl.done.clone()
    }
}

/// A stream's end of the job, which its connection drives.
pub struct StreamIo {
    pub job: Arc<Job>,
    pub stream: u32,
    pub route: Arc<Route>,
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn now_unix_ms() -> u64 {
    unix_ms(SystemTime::now())
}

fn stopping() -> Failure {
    Failure::new(Code::Conflict, "the sandbox is shutting down").retry()
}

/// A request's timeout, if it is one the supervisor takes. Zero would end
/// the command before the agent got its start, and a time past
/// [`enclo_ctl::MAX_TIMEOUT_SECS`] is a mistake or a probe.
fn checked_timeout(secs: u64) -> Result<Duration, Failure> {
    if secs == 0 || secs > enclo_ctl::MAX_TIMEOUT_SECS {
        return Err(Failure::new(
            Code::InvalidArgument,
            format!(
                "a timeout is from 1 to {} seconds, and this one is {secs}",
                enclo_ctl::MAX_TIMEOUT_SECS
            ),
        ));
    }
    Ok(Duration::from_secs(secs))
}

impl Jobs {
    pub fn new(
        config: Config,
        next_exec: u64,
        facts: Facts,
        clock: Clock,
        free_space: FreeSpace,
    ) -> Arc<Jobs> {
        let now = clock();
        Arc::new(Jobs {
            config,
            deadline: AtomicU64::new(0),
            repliers: AtomicUsize::new(0),
            inner: Mutex::new(Inner {
                phase: Phase::Booting,
                boot_error: None,
                jobs: BTreeMap::new(),
                holds: 0,
                last_activity: now,
                next_exec,
                boot_ms_unclaimed: None,
                freeze: None,
                end: None,
                reply: None,
                execs_total: 0,
                mux: None,
                facts,
            }),
            changed: Condvar::new(),
            clock,
            free_space,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    pub fn phase(&self) -> Phase {
        self.lock().phase
    }

    /// The free space on the host volume that holds the execs.
    pub fn free_bytes(&self) -> io::Result<u64> {
        (self.free_space)()
    }

    pub fn facts(&self) -> Facts {
        self.lock().facts.clone()
    }

    pub fn set_vm_pid(&self, pid: u32) {
        self.lock().facts.vm_pid = Some(pid);
    }

    pub fn mux(&self) -> Option<Arc<Mux>> {
        self.lock().mux.clone()
    }

    /// The VM is up. Requests that waited for it go on.
    pub fn serving(&self, mux: Arc<Mux>, boot_ms: f64) {
        let mut inner = self.lock();
        inner.facts.boot_ms = Some(boot_ms);
        inner.facts.agent_version = Some(mux.hello.agent_version.clone());
        inner.facts.capabilities = mux.hello.capabilities.clone();
        inner.boot_ms_unclaimed = Some(boot_ms);
        inner.mux = Some(mux);
        inner.last_activity = (self.clock)();
        // A shutdown asked for during the boot is carried out now, and
        // nothing new may start before it.
        if inner.phase == Phase::Booting {
            inner.phase = if inner.end.is_some() {
                Phase::Stopping
            } else {
                Phase::Serving
            };
        }
        self.changed.notify_all();
    }

    /// The VM did not come up. Requests that waited for it are told why.
    pub fn boot_failed(&self, error: String) {
        let mut inner = self.lock();
        inner.phase = Phase::Gone;
        inner.boot_error = Some(error);
        self.changed.notify_all();
    }

    /// Waits while the VM boots, and turns a request away when it is
    /// shutting down or gone.
    fn wait_ready(&self) -> Result<MutexGuard<'_, Inner>, Failure> {
        let mut inner = self.lock();
        loop {
            match inner.phase {
                Phase::Booting => {
                    inner = self.changed.wait(inner).unwrap_or_else(|p| p.into_inner());
                }
                Phase::Serving => return Ok(inner),
                Phase::Stopping => return Err(stopping()),
                // After a VM that served, this is the last moment of its
                // shutdown: the process exits as soon as its repliers are
                // done. A client that asks again finds the lock free and
                // boots a new VM, so it is told to retry, as while stopping.
                // Only a boot that failed is a refusal.
                Phase::Gone => {
                    return Err(match &inner.boot_error {
                        Some(error) => Failure::new(Code::Unavailable, error.clone()),
                        None => stopping(),
                    });
                }
            }
        }
    }

    /// Waits for the boot to end the way an exec does, without taking a
    /// slot.
    #[cfg(test)]
    pub fn ready(&self) -> Result<(), Failure> {
        self.wait_ready().map(drop)
    }

    /// Waits while the VM boots, for `wait` and `kill`, which are about
    /// commands that run already. Those still run while the VM stops, and
    /// their waiters and killers are answered then too. Only a boot that
    /// failed turns them away.
    pub fn booted(&self) -> Result<(), Failure> {
        let mut inner = self.lock();
        while inner.phase == Phase::Booting {
            inner = self.changed.wait(inner).unwrap_or_else(|p| p.into_inner());
        }
        match (&inner.phase, &inner.boot_error) {
            (Phase::Gone, Some(error)) => Err(Failure::new(Code::Unavailable, error.clone())),
            _ => Ok(()),
        }
    }

    /// Checks what every new job needs: room for one more, and room on the
    /// host for its output.
    fn admit(&self, inner: &Inner) -> Result<(), Failure> {
        if inner.jobs.len() >= self.config.max_execs {
            return Err(Failure::new(
                Code::QuotaExceeded,
                format!(
                    "{} commands are running in this sandbox, which is as many as it runs at once",
                    inner.jobs.len()
                ),
            ));
        }
        if let Ok(free) = (self.free_space)()
            && free < self.config.min_free_bytes
        {
            return Err(Failure::new(
                Code::InsufficientStorage,
                format!(
                    "the host volume has {} MiB free, and a command needs at least {} MiB",
                    free >> 20,
                    self.config.min_free_bytes >> 20
                ),
            ));
        }
        Ok(())
    }

    /// Makes the next exec directory with its request and its empty output
    /// files, all private. A number taken by a directory nobody knows of is
    /// skipped.
    fn make_exec_dir(
        &self,
        inner: &mut Inner,
        kind: ExecKind,
        commands: Vec<RecordedCommand>,
    ) -> Result<(u64, PathBuf, u64), Failure> {
        let internal =
            |what: &str, e: io::Error| Failure::new(Code::Internal, format!("{what}: {e}"));
        for _ in 0..1000 {
            let exec = inner.next_exec;
            inner.next_exec += 1;
            let dir = self.config.execs_dir.join(exec.to_string());
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                // The execs directory alone, never the sandbox directory
                // above it: a sandbox that was removed under its VM must not
                // come back as a directory of execs. The timer shuts the VM
                // down for it soon after.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    match fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&self.config.execs_dir)
                    {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            return Err(Failure::new(
                                Code::Unavailable,
                                "the sandbox's directory is gone, so the sandbox is shutting down",
                            ));
                        }
                        Err(e) => return Err(internal("creating the exec directory", e)),
                    }
                    inner.next_exec -= 1;
                    continue;
                }
                Err(e) => return Err(internal("creating the exec directory", e)),
            }
            let started_unix_ms = now_unix_ms();
            let record = RequestRecord {
                v: 1,
                exec,
                kind,
                commands,
                started_unix_ms,
            };
            let made = state::write_json(&dir.join(files::REQUEST), &record).and_then(|()| {
                for name in [files::STDOUT, files::STDERR] {
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(dir.join(name))?;
                }
                Ok(())
            });
            if let Err(e) = made {
                let _ = fs::remove_dir_all(&dir);
                return Err(internal("writing the exec's request", e));
            }
            return Ok((exec, dir, started_unix_ms));
        }
        Err(Failure::new(
            Code::Internal,
            "a thousand exec numbers in a row were taken",
        ))
    }

    /// Accepts an exec: checks it, makes its directory and starts its
    /// thread. Returns its number and, for the first job of this VM's life,
    /// the boot's figure.
    pub fn submit(
        self: &Arc<Self>,
        request: ExecRequest,
    ) -> Result<(Arc<Job>, Option<f64>), Failure> {
        if request.commands.is_empty() {
            return Err(Failure::new(
                Code::InvalidArgument,
                "there is no command to run",
            ));
        }
        if request.commands.iter().any(|c| c.argv.is_empty()) {
            return Err(Failure::new(
                Code::InvalidArgument,
                "a command has an empty argv",
            ));
        }
        for command in &request.commands {
            checked_timeout(command.timeout_secs)?;
        }
        let accepted = Instant::now();
        let mut inner = self.wait_ready()?;
        self.admit(&inner)?;
        let recorded = request
            .commands
            .iter()
            .map(|c| RecordedCommand {
                argv: shown_argv(&c.argv),
                cwd: c.cwd.clone(),
                timeout_secs: c.timeout_secs,
            })
            .collect();
        let (exec, dir, started_unix_ms) =
            self.make_exec_dir(&mut inner, ExecKind::Exec, recorded)?;
        let job = Arc::new(Job {
            exec,
            kind: ExecKind::Exec,
            argv: shown_argv(&request.commands[0].argv),
            started_unix_ms,
            timeout_secs: request
                .commands
                .iter()
                .fold(0, |sum: u64, c| sum.saturating_add(c.timeout_secs)),
            ctl: Mutex::new(JobCtl::default()),
            changed: Condvar::new(),
        });
        let boot_ms = self.register(&mut inner, &job);
        let mux = inner.mux.clone().expect("a serving supervisor has a mux");
        drop(inner);
        self.touch_used();

        let (jobs, theirs) = (Arc::clone(self), Arc::clone(&job));
        let spawned = thread::Builder::new()
            .name(format!("job-{exec}"))
            .spawn(move || jobs.run_exec(&mux, &theirs, request, &dir, accepted, boot_ms));
        if let Err(e) = spawned {
            self.give_up_on(&job, format!("starting the thread of the command: {e}"));
        }
        Ok((job, boot_ms))
    }

    /// Accepts a stream: as [`Jobs::submit`], with one command whose stdin
    /// and stdout are the connection's.
    pub fn submit_stream(self: &Arc<Self>, request: StreamRequest) -> Result<StreamIo, Failure> {
        let (argv, helper) = match (&request.helper, &request.argv) {
            (Some(helper), None) => {
                if helper != "tar-in" && helper != "tar-out" {
                    return Err(Failure::new(
                        Code::InvalidArgument,
                        format!("there is no helper called {helper:?}"),
                    ));
                }
                (request.args.clone(), helper.clone())
            }
            (None, Some(argv)) if !argv.is_empty() => (argv.clone(), String::new()),
            _ => {
                return Err(Failure::new(
                    Code::InvalidArgument,
                    "a stream names exactly one of helper and argv",
                ));
            }
        };
        let timeout = match request.timeout_secs {
            Some(secs) => checked_timeout(secs)?,
            None => STREAM_TIMEOUT,
        };
        let accepted = Instant::now();
        let mut inner = self.wait_ready()?;
        if !helper.is_empty()
            && !inner
                .facts
                .capabilities
                .iter()
                .any(|c| c == capability::FS_TAR)
        {
            return Err(Failure::new(
                Code::NotSupported,
                "the guest image of this sandbox has no file transfer helper. Reinstall enclo, \
                 or run `make guest`, and stop the sandbox so it boots the new image",
            ));
        }
        self.admit(&inner)?;
        let mut shown = Vec::new();
        if !helper.is_empty() {
            shown.push(helper.clone());
        }
        shown.extend(shown_argv(&argv));
        let recorded = vec![RecordedCommand {
            argv: shown.clone(),
            cwd: String::new(),
            timeout_secs: timeout.as_secs(),
        }];
        let (exec, dir, started_unix_ms) =
            self.make_exec_dir(&mut inner, ExecKind::Stream, recorded)?;
        let job = Arc::new(Job {
            exec,
            kind: ExecKind::Stream,
            argv: shown,
            started_unix_ms,
            timeout_secs: timeout.as_secs(),
            ctl: Mutex::new(JobCtl::default()),
            changed: Condvar::new(),
        });
        let boot_ms = self.register(&mut inner, &job);
        let mux = inner.mux.clone().expect("a serving supervisor has a mux");
        let stderr = Sink::open(
            Some(&dir.join(files::STDERR)),
            Target::Stderr,
            Some(STREAM_STDERR_LIMIT),
        );
        let (stream, route) = mux.open(Out::Queue(VecDeque::new()), stderr, Some(STREAM_WINDOW));
        drop(inner);
        self.touch_used();

        let start = ExecStart {
            argv,
            stdin: true,
            helper,
            out_window: STREAM_WINDOW,
            ..ExecStart::default()
        };
        let (jobs, theirs, their_route) = (Arc::clone(self), Arc::clone(&job), Arc::clone(&route));
        let spawned = thread::Builder::new()
            .name(format!("job-{exec}"))
            .spawn(move || {
                jobs.run_stream(
                    &mux,
                    &theirs,
                    (stream, &their_route),
                    start,
                    timeout,
                    accepted,
                    boot_ms,
                );
            });
        if let Err(e) = spawned {
            self.give_up_on(&job, format!("starting the thread of the command: {e}"));
        }
        Ok(StreamIo { job, stream, route })
    }

    /// Puts a job in the table. Under the same hold as the phase check, so
    /// the idle timer either sees it or the job sees the shutdown.
    fn register(&self, inner: &mut Inner, job: &Arc<Job>) -> Option<f64> {
        inner.jobs.insert(job.exec, Arc::clone(job));
        inner.last_activity = (self.clock)();
        inner.execs_total += 1;
        inner.boot_ms_unclaimed.take()
    }

    fn give_up_on(&self, job: &Job, error: String) {
        let record = ExecRecord::failed(&self.config.sandbox, job.exec, error, Code::Internal);
        let dir = self.config.execs_dir.join(job.exec.to_string());
        self.publish(&dir, job, record);
    }

    /// The exec's thread.
    fn run_exec(
        &self,
        mux: &Mux,
        job: &Job,
        request: ExecRequest,
        dir: &Path,
        accepted: Instant,
        boot_ms: Option<f64>,
    ) {
        let ladder = Ladder {
            kill_grace: request
                .kill_grace_ms
                .map_or(self.config.kill_grace, Duration::from_millis),
            give_up: self.config.give_up,
        };
        let mut commands = Vec::new();
        let mut halted: Option<Halt> = None;
        for command in &request.commands {
            if halted.is_some() {
                commands.push(CommandRecord::not_run());
                continue;
            }
            let limit = request.output_limit_bytes;
            let stdout = Sink::open(Some(&dir.join(files::STDOUT)), Target::Stdout, limit);
            let stderr = Sink::open(Some(&dir.join(files::STDERR)), Target::Stderr, limit);
            let (stream, route) = mux.open(Out::Sink(stdout), stderr, None);
            self.touch_used();
            let start = ExecStart {
                argv: command.argv.clone(),
                env: command.env.clone(),
                cwd: command.cwd.clone(),
                user: command.user.clone(),
                ..ExecStart::default()
            };
            let ran = run_command(
                mux,
                stream,
                &route,
                start,
                Duration::from_secs(command.timeout_secs),
                &ladder,
                &mut || job.take_kill(),
            );
            let (record, verdict) = judge(ran, mux);
            let succeeded = record.status == Status::Exited && record.exit_code == Some(0);
            commands.push(record);
            match verdict {
                Some(halt) => halted = Some(halt),
                None if request.stop_on_failure && !succeeded => {
                    halted = Some(Halt::default());
                }
                None => {}
            }
        }
        let total_ms = accepted.elapsed().as_millis() as u64;
        let record = self.record(job, commands, boot_ms, total_ms, halted.unwrap_or_default());
        self.publish(dir, job, record);
    }

    /// The stream's thread. Its connection moves the bytes, and this
    /// thread runs the command and its ladder.
    #[allow(clippy::too_many_arguments)]
    fn run_stream(
        &self,
        mux: &Mux,
        job: &Job,
        (stream, route): (u32, &Route),
        start: ExecStart,
        timeout: Duration,
        accepted: Instant,
        boot_ms: Option<f64>,
    ) {
        let ladder = Ladder {
            kill_grace: self.config.kill_grace,
            give_up: self.config.give_up,
        };
        let ran = run_command(mux, stream, route, start, timeout, &ladder, &mut || {
            job.take_kill()
        });
        let overrun = ran.as_ref().is_ok_and(|ran| ran.overrun);
        let (record, verdict) = judge(ran, mux);
        let total_ms = accepted.elapsed().as_millis() as u64;
        let mut record = self.record(
            job,
            vec![record],
            boot_ms,
            total_ms,
            verdict.unwrap_or_default(),
        );
        if overrun {
            record.status = Status::Failed;
            record.exit_code = enclo_ctl::EXIT_FAILED;
            record.error = Some("the guest sent more output than it was allowed".to_owned());
            record.error_code = Some(Code::Internal.as_str().to_owned());
        }
        let dir = self.config.execs_dir.join(job.exec.to_string());
        self.publish(&dir, job, record);
    }

    fn record(
        &self,
        job: &Job,
        commands: Vec<CommandRecord>,
        boot_ms: Option<f64>,
        total_ms: u64,
        halt: Halt,
    ) -> ExecRecord {
        let mut record = summarize(&self.config.sandbox, job.exec, commands, boot_ms, total_ms);
        record.ended_by = halt.ended_by;
        if halt.ended_by == Some(EndedBy::Shutdown) && record.status == Status::SandboxStopped {
            record.error = Some(SHUT_DOWN_TEXT.to_owned());
            record.error_code = Some(Code::Unavailable.as_str().to_owned());
        }
        if halt.gave_up {
            say!(
                "enclo-shim: exec {} did not end after SIGKILL, so it was given up on and the \
                 agent is marked unhealthy",
                job.exec
            );
        }
        if halt.not_taken {
            say!(
                "enclo-shim: the agent did not take the start of exec {} in time, so the \
                 command never ran and the agent is marked unhealthy",
                job.exec
            );
        }
        record
    }

    /// Writes the record, tells its waiters, and lets the job go.
    fn publish(&self, dir: &Path, job: &Job, record: ExecRecord) {
        let path = dir.join(files::RESULT);
        // A full host volume is the likely reason for a failure, and the
        // free space comes back. A directory that was removed does not.
        for attempt in 0.. {
            match state::write_json(&path, &record) {
                Ok(()) => break,
                Err(_) if !dir.exists() => break,
                Err(e) if attempt >= 60 || self.phase() == Phase::Gone => {
                    say!(
                        "enclo-shim: the result of exec {} could not be written: {e}",
                        job.exec
                    );
                    break;
                }
                Err(_) => thread::sleep(Duration::from_secs(1)),
            }
        }
        // The job leaves the running set before its waiters hear it ended,
        // so a client that starts the next command at once has its slot.
        // Anyone who looks the job up in between finds the result file.
        {
            let mut inner = self.lock();
            inner.jobs.remove(&job.exec);
            inner.last_activity = (self.clock)();
            self.changed.notify_all();
        }
        job.finish(record);
        self.touch_used();
        self.prune();
    }

    pub fn touch_used(&self) {
        let _ = state::touch(&self.config.used_file);
    }

    pub fn job(&self, exec: u64) -> Option<Arc<Job>> {
        self.lock().jobs.get(&exec).cloned()
    }

    pub fn running(&self) -> Vec<Arc<Job>> {
        self.lock().jobs.values().cloned().collect()
    }

    /// Asks the named job, or every job, to end. Returns the jobs asked.
    pub fn kill(&self, exec: Option<u64>, ask: Ask) -> Result<Vec<Arc<Job>>, Failure> {
        self.booted()?;
        let targets = match exec {
            Some(exec) => match self.job(exec) {
                Some(job) => vec![job],
                None => {
                    return Err(Failure::new(
                        Code::NotFound,
                        format!("exec {exec} is not running"),
                    ));
                }
            },
            None => self.running(),
        };
        for job in &targets {
            job.request_kill(ask);
        }
        Ok(targets)
    }

    /// Asks for the VM to be shut down. The first request decides the
    /// reason and the grace, and from here on nothing new starts.
    pub fn request_shutdown(&self, reason: Reason, grace_ms: u32) {
        let mut inner = self.lock();
        Self::request_shutdown_locked(&mut inner, reason, grace_ms);
        self.changed.notify_all();
    }

    /// [`Jobs::request_shutdown`] when no command runs. Otherwise it
    /// returns how many do, and changes nothing. A shutdown already under
    /// way is joined whatever runs, since it ends those commands anyway.
    pub fn request_shutdown_if_idle(&self, reason: Reason, grace_ms: u32) -> Result<(), usize> {
        let mut inner = self.lock();
        let running = inner.jobs.len();
        if inner.end.is_none() && running > 0 {
            return Err(running);
        }
        Self::request_shutdown_locked(&mut inner, reason, grace_ms);
        self.changed.notify_all();
        Ok(())
    }

    fn request_shutdown_locked(inner: &mut Inner, reason: Reason, grace_ms: u32) {
        if inner.end.is_none() {
            inner.end = Some(End { reason, grace_ms });
        }
        // A VM that goes away during its boot is a boot that failed, and
        // those waiting for it are told so by the boot, not turned away
        // as if a stop were under way.
        let vm_went = matches!(reason, Reason::VmDied | Reason::Guest);
        match inner.phase {
            Phase::Booting if vm_went => {}
            Phase::Booting | Phase::Serving => inner.phase = Phase::Stopping,
            Phase::Stopping | Phase::Gone => {}
        }
    }

    /// Waits for a request to shut down.
    pub fn wait_end(&self) -> End {
        let mut inner = self.lock();
        loop {
            if let Some(end) = inner.end {
                return end;
            }
            inner = self.changed.wait(inner).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// The request to shut down, if there is one yet.
    pub fn end(&self) -> Option<End> {
        self.lock().end
    }

    /// The VM is gone. Shutdown waiters get `reply`.
    pub fn gone(&self, reply: ShutdownReply) {
        let mut inner = self.lock();
        inner.phase = Phase::Gone;
        inner.reply = Some(reply);
        self.changed.notify_all();
    }

    /// Waits for the end of the shutdown and its outcome.
    pub fn wait_reply(&self) -> ShutdownReply {
        let mut inner = self.lock();
        loop {
            if let Some(reply) = &inner.reply {
                return reply.clone();
            }
            inner = self.changed.wait(inner).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Waits until no job is left, for `patience` at most.
    pub fn wait_idle(&self, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        let mut inner = self.lock();
        while !inner.jobs.is_empty() && Instant::now() < deadline {
            inner = wait_until(&self.changed, inner, deadline);
        }
        inner.jobs.is_empty()
    }

    /// The idle timer's question, asked and acted on in one go: with no job
    /// and no hold for the idle timeout, the VM is shut down.
    /// Sets when the time to live runs out, in Unix seconds.
    pub fn set_deadline(&self, expires_at_unix: Option<u64>) {
        self.deadline
            .store(expires_at_unix.unwrap_or(0), Ordering::SeqCst);
    }

    /// Stops the VM when the wall clock is past its deadline. The wall clock
    /// keeps counting while the host sleeps, so a deadline that passed in
    /// the night is acted on when the host wakes.
    pub fn deadline_check(&self, wall: SystemTime) -> bool {
        let deadline = self.deadline.load(Ordering::SeqCst);
        let now = wall.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let due = deadline != 0 && now >= deadline && self.lock().end.is_none();
        if due {
            self.request_shutdown(Reason::Expired, 5000);
        }
        due
    }

    pub fn idle_check(&self, now: Instant) -> bool {
        let mut inner = self.lock();
        let idle = self.config.idle_timeout;
        let expired = inner.phase == Phase::Serving
            && inner.end.is_none()
            && inner.jobs.is_empty()
            && inner.holds == 0
            && !idle.is_zero()
            && now.saturating_duration_since(inner.last_activity) >= idle;
        if expired {
            Self::request_shutdown_locked(&mut inner, Reason::Idle, 5000);
            self.changed.notify_all();
        }
        expired
    }

    /// Takes the freeze for a connection. Only one connection holds one.
    pub fn begin_freeze(&self, timeout: Duration) -> Result<Arc<Mux>, Failure> {
        let mut inner = self.wait_ready()?;
        if inner.freeze.is_some() {
            return Err(Failure::new(
                Code::Conflict,
                "another connection holds a freeze of this sandbox",
            )
            .retry());
        }
        inner.freeze = Some(Freeze {
            until: (self.clock)() + timeout,
            expired: false,
            by_shutdown: false,
        });
        inner.holds += 1;
        Ok(inner.mux.clone().expect("a serving supervisor has a mux"))
    }

    /// Gives the freeze back, when the agent refused it or the connection
    /// is done with it. Says whether it was still held: not expired and
    /// not thawed by a shutdown.
    pub fn end_freeze(&self) -> bool {
        let mut inner = self.lock();
        let held = inner
            .freeze
            .take()
            .is_some_and(|f| !f.expired && !f.by_shutdown);
        inner.holds = inner.holds.saturating_sub(1);
        inner.last_activity = (self.clock)();
        held
    }

    /// Whether the freeze was thawed by the shutdown, in which case its
    /// holder has nothing left to thaw.
    pub fn thawed_by_shutdown(&self) -> bool {
        self.lock().freeze.as_ref().is_some_and(|f| f.by_shutdown)
    }

    /// Marks a freeze whose time is up: the agent has thawed by now.
    pub fn freeze_check(&self, now: Instant) {
        if let Some(freeze) = self.lock().freeze.as_mut()
            && now >= freeze.until
        {
            freeze.expired = true;
        }
    }

    /// Marks the freeze as thawed by the shutdown, and says whether there
    /// was one to thaw.
    pub fn thaw_for_shutdown(&self) -> bool {
        match self.lock().freeze.as_mut() {
            Some(freeze) if !freeze.expired && !freeze.by_shutdown => {
                freeze.by_shutdown = true;
                true
            }
            _ => false,
        }
    }

    pub fn execs_total(&self) -> u64 {
        self.lock().execs_total
    }

    /// The `status` operation's answer.
    pub fn status(&self) -> StatusReply {
        let now = self.now();
        let inner = self.lock();
        let busy = !inner.jobs.is_empty() || inner.holds > 0;
        StatusReply {
            v: 1,
            shim_version: env!("CARGO_PKG_VERSION").to_owned(),
            agent_version: inner.facts.agent_version.clone(),
            sandbox: self.config.sandbox.clone(),
            state: match inner.phase {
                Phase::Booting => enclo_ctl::VmPhase::Booting,
                Phase::Serving => enclo_ctl::VmPhase::Running,
                Phase::Stopping | Phase::Gone => enclo_ctl::VmPhase::Stopping,
            },
            pid: inner.facts.pid,
            vm_pid: inner.facts.vm_pid,
            started_unix_ms: inner.facts.started_unix_ms,
            boot_ms: inner.facts.boot_ms,
            idle_timeout_secs: self.config.idle_timeout.as_secs(),
            idle_for_ms: if busy {
                0
            } else {
                now.saturating_duration_since(inner.last_activity)
                    .as_millis() as u64
            },
            frozen: inner
                .freeze
                .as_ref()
                .is_some_and(|f| !f.expired && !f.by_shutdown),
            unhealthy: inner.mux.as_ref().is_some_and(|m| m.unhealthy()),
            execs: inner
                .jobs
                .values()
                .map(|job| RunningExec {
                    exec: job.exec,
                    kind: job.kind,
                    argv: job.argv.clone(),
                    started_unix_ms: job.started_unix_ms,
                    timeout_secs: job.timeout_secs,
                })
                .collect(),
        }
    }

    /// Removes the finished exec directories past the newest
    /// `keep_execs`, keeping every running one and every recent one.
    pub fn prune(&self) {
        let running: Vec<u64> = self.lock().jobs.keys().copied().collect();
        let finished = finished_execs(&self.config.execs_dir, &running);
        for exec in prune_plan(
            finished,
            self.config.keep_execs,
            SystemTime::now(),
            self.config.prune_age,
        ) {
            let _ = fs::remove_dir_all(self.config.execs_dir.join(exec.to_string()));
        }
    }
}

/// How a command's end stops the rest of its job.
#[derive(Clone, Copy, Debug, Default)]
struct Halt {
    ended_by: Option<EndedBy>,
    /// The command did not end after SIGKILL.
    gave_up: bool,
    /// The agent never took the command's start, so it never ran.
    not_taken: bool,
}

/// What one command's end makes of its record, and whether the job stops
/// there.
fn judge(ran: io::Result<Ran>, mux: &Mux) -> (CommandRecord, Option<Halt>) {
    let shutdown = || {
        if mux.powering_off() {
            Some(EndedBy::Shutdown)
        } else {
            None
        }
    };
    let stopped = |ran: &Ran| CommandRecord {
        status: Status::SandboxStopped,
        exit_code: None,
        signal: None,
        duration_ms: ran.host.as_millis() as u64,
        stdout_bytes: ran.stdout_seen,
        stderr_bytes: ran.stderr_seen,
        stdout_truncated: ran.stdout_truncated,
        stderr_truncated: ran.stderr_truncated,
    };
    let ran = match ran {
        Ok(ran) => ran,
        // The start could not be sent: the link is going down.
        Err(_) => {
            return (
                CommandRecord {
                    status: Status::SandboxStopped,
                    ..CommandRecord::not_run()
                },
                Some(Halt {
                    ended_by: shutdown(),
                    gave_up: false,
                    not_taken: false,
                }),
            );
        }
    };
    let from_exit = |exit: &ExecExit| CommandRecord {
        status: if exit.signal != 0 {
            Status::Signaled
        } else {
            Status::Exited
        },
        exit_code: Some(exit.code),
        signal: (exit.signal != 0).then_some(exit.signal),
        ..stopped(&ran)
    };
    // A start the agent never took was not signalled, so nothing was given
    // up on. The writer has marked the agent unhealthy for it already.
    let gave_up = ran.started && ran.exit.is_none() && !ran.link_ended;
    if gave_up {
        mux.set_unhealthy();
    }
    let not_taken = !ran.started;
    match (&ran.exit, ran.why) {
        (None, _) if ran.link_ended => (
            stopped(&ran),
            Some(Halt {
                ended_by: shutdown(),
                gave_up: false,
                not_taken: false,
            }),
        ),
        (Some(_), None) if ran.after_poweroff => (
            stopped(&ran),
            Some(Halt {
                ended_by: Some(EndedBy::Shutdown),
                gave_up: false,
                not_taken: false,
            }),
        ),
        (_, Some(Why::Timeout)) => (
            CommandRecord {
                status: Status::TimedOut,
                exit_code: None,
                signal: None,
                ..stopped(&ran)
            },
            Some(Halt {
                ended_by: Some(EndedBy::Timeout),
                gave_up,
                not_taken,
            }),
        ),
        (exit, Some(Why::Asked)) => (
            exit.as_ref().map_or_else(
                || CommandRecord {
                    status: Status::Signaled,
                    exit_code: Some(128 + libc::SIGKILL),
                    signal: Some(libc::SIGKILL),
                    ..stopped(&ran)
                },
                from_exit,
            ),
            Some(Halt {
                ended_by: Some(EndedBy::Kill),
                gave_up,
                not_taken: false,
            }),
        ),
        (Some(exit), None) => (from_exit(exit), None),
        // Not reached: the ladder gives up only after it signalled.
        (None, None) => (stopped(&ran), Some(Halt::default())),
    }
}

/// The highest exec number in `execs_dir`, plus one.
pub fn next_exec_number(execs_dir: &Path) -> u64 {
    numbered(execs_dir).into_iter().max().map_or(1, |n| n + 1)
}

fn numbered(execs_dir: &Path) -> Vec<u64> {
    let Ok(entries) = fs::read_dir(execs_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .collect()
}

/// Writes the lost record into every exec directory that has no result:
/// its supervisor is gone, and nobody else will ever write one. Returns how
/// many there were.
pub fn finalise_lost(execs_dir: &Path, sandbox: &str) -> usize {
    let mut lost = 0;
    for exec in numbered(execs_dir) {
        let dir = execs_dir.join(exec.to_string());
        let path = dir.join(files::RESULT);
        if !dir.is_dir() || path.exists() {
            continue;
        }
        if state::write_json(&path, &ExecRecord::lost(sandbox, exec)).is_ok() {
            lost += 1;
        }
    }
    lost
}

/// The finished execs, with the time each result was written.
fn finished_execs(execs_dir: &Path, running: &[u64]) -> Vec<(u64, SystemTime)> {
    numbered(execs_dir)
        .into_iter()
        .filter(|exec| !running.contains(exec))
        .filter_map(|exec| {
            let result = execs_dir.join(exec.to_string()).join(files::RESULT);
            let written = fs::metadata(result).ok()?.modified().ok()?;
            Some((exec, written))
        })
        .collect()
}

/// Which finished execs to remove: all but the newest `keep`, and of those
/// only the ones whose result is at least `min_age` old. A running exec is
/// never in `finished`.
pub fn prune_plan(
    mut finished: Vec<(u64, SystemTime)>,
    keep: usize,
    now: SystemTime,
    min_age: Duration,
) -> Vec<u64> {
    finished.sort_by_key(|&(exec, _)| std::cmp::Reverse(exec));
    finished
        .into_iter()
        .skip(keep)
        .filter(|(_, written)| now.duration_since(*written).unwrap_or_default() >= min_age)
        .map(|(exec, _)| exec)
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};

    use enclo_ctl::Command as CtlCommand;
    use enclo_proto::{
        Body, Bye, ExecOutput, ExecSignal, ExecWindow, Frame, FsState, Hello, PROTOCOL_VERSION,
        Ready, read_frame, write_frame,
    };

    use super::*;
    use crate::mux::tests::{exit, mux_over, mux_with_agent, output};

    /// Short, so a test that goes through SIGTERM and SIGKILL takes a
    /// fraction of a second.
    const TEST_LADDER: Ladder = Ladder {
        kill_grace: Duration::from_millis(150),
        give_up: Duration::from_millis(150),
    };

    fn temp_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("enclo-jobs-{name}-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        path
    }

    /// Runs one command with its output in two files named after `name`.
    fn run_one(
        mux: &Mux,
        name: &str,
        timeout: Duration,
        limit: Option<u64>,
        ask: &mut dyn FnMut() -> Option<Ask>,
    ) -> (Ran, Vec<u8>, Vec<u8>) {
        let (out, err) = (
            temp_path(&format!("{name}-out")),
            temp_path(&format!("{name}-err")),
        );
        let (stream, route) = mux.open(
            Out::Sink(Sink::open(Some(&out), Target::Stdout, limit)),
            Sink::open(Some(&err), Target::Stderr, limit),
            None,
        );
        let ran = run_command(
            mux,
            stream,
            &route,
            ExecStart::default(),
            timeout,
            &TEST_LADDER,
            ask,
        )
        .unwrap();
        let read = |path: &Path| {
            let bytes = fs::read(path).unwrap_or_default();
            let _ = fs::remove_file(path);
            bytes
        };
        (ran, read(&out), read(&err))
    }

    fn signals(asked: &Receiver<Frame>) -> Vec<i32> {
        asked
            .try_iter()
            .filter_map(|frame| match frame.body {
                Some(Body::ExecSignal(signal)) => Some(signal.signal),
                _ => None,
            })
            .collect()
    }

    fn never() -> impl FnMut() -> Option<Ask> {
        || None
    }

    #[test]
    fn an_exit_code_and_a_signal_are_told_apart() {
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::ExecStart(_)) if frame.stream == 1 => {
                vec![output(1, 1, b"out"), output(1, 2, b"err"), exit(1, 3, 0)]
            }
            Some(Body::ExecStart(_)) => vec![exit(frame.stream, 137, 9)],
            _ => Vec::new(),
        });
        let (ran, out, err) = run_one(&mux, "exited", Duration::from_secs(5), None, &mut never());
        let exit = ran.exit.unwrap();
        assert_eq!((exit.code, exit.signal, ran.why), (3, 0, None));
        assert_eq!((out.as_slice(), err.as_slice()), (&b"out"[..], &b"err"[..]));
        assert_eq!((ran.stdout_seen, ran.stderr_seen), (3, 3));
        let (ran, _, _) = run_one(&mux, "signaled", Duration::from_secs(5), None, &mut never());
        assert_eq!(ran.exit.unwrap().signal, 9);
    }

    #[test]
    fn a_command_over_its_time_gets_sigterm_and_then_sigkill() {
        // It prints, shrugs off SIGTERM with one more line, and goes only
        // when it is killed.
        let (mux, asked) = mux_with_agent(|frame| match &frame.body {
            Some(Body::ExecStart(_)) => vec![output(1, 1, b"partial ")],
            Some(Body::ExecSignal(signal)) if signal.signal == libc::SIGTERM => {
                vec![output(1, 1, b"told to stop ")]
            }
            Some(Body::ExecSignal(_)) => vec![output(1, 2, b"killed"), exit(1, 137, 9)],
            _ => Vec::new(),
        });
        let started = Instant::now();
        let (ran, out, err) = run_one(
            &mux,
            "ladder",
            Duration::from_millis(300),
            None,
            &mut never(),
        );
        let took = started.elapsed();
        assert_eq!(ran.why, Some(Why::Timeout));
        assert_eq!(ran.exit.unwrap().signal, 9);
        assert_eq!(signals(&asked), [libc::SIGTERM, libc::SIGKILL]);
        assert!(
            took >= Duration::from_millis(300) + TEST_LADDER.kill_grace,
            "{took:?}"
        );
        assert_eq!(out, b"partial told to stop ");
        assert_eq!(err, b"killed");
    }

    #[test]
    fn a_command_that_goes_at_sigterm_is_not_killed() {
        let (mux, asked) = mux_with_agent(|frame| match &frame.body {
            Some(Body::ExecSignal(_)) => vec![exit(1, 143, 15)],
            _ => Vec::new(),
        });
        let (ran, _, _) = run_one(
            &mux,
            "gentle",
            Duration::from_millis(100),
            None,
            &mut never(),
        );
        assert_eq!(ran.why, Some(Why::Timeout));
        assert_eq!(signals(&asked), [libc::SIGTERM]);
    }

    #[test]
    fn a_command_that_survives_sigkill_is_given_up_on() {
        let (mux, asked) = mux_with_agent(|frame| match &frame.body {
            Some(Body::ExecStart(_)) => vec![output(1, 1, b"kept")],
            _ => Vec::new(),
        });
        let started = Instant::now();
        let (ran, out, _) = run_one(
            &mux,
            "stuck",
            Duration::from_millis(100),
            None,
            &mut never(),
        );
        let took = started.elapsed();
        assert!(ran.exit.is_none() && !ran.link_ended);
        assert_eq!(signals(&asked), [libc::SIGTERM, libc::SIGKILL]);
        assert!(took >= Duration::from_millis(100) + TEST_LADDER.kill_grace + TEST_LADDER.give_up);
        assert!(took < Duration::from_secs(3), "{took:?}");
        assert_eq!(out, b"kept");
        // The judge marks the agent as one that stopped answering.
        let (record, halt) = judge(Ok(ran), &mux);
        assert_eq!(record.status, Status::TimedOut);
        assert!(halt.unwrap().gave_up);
        assert!(mux.unhealthy());
    }

    #[test]
    fn an_ask_ends_the_command_with_its_own_signal_and_grace() {
        let (mux, asked) = mux_with_agent(|frame| match &frame.body {
            Some(Body::ExecSignal(signal)) if signal.signal == libc::SIGINT => Vec::new(),
            Some(Body::ExecSignal(_)) => vec![exit(1, 137, 9)],
            _ => Vec::new(),
        });
        let mut once = Some(Ask {
            signal: libc::SIGINT,
            grace: Duration::from_millis(50),
        });
        let (ran, _, _) = run_one(&mux, "asked", Duration::from_secs(10), None, &mut || {
            once.take()
        });
        assert_eq!(ran.why, Some(Why::Asked));
        assert_eq!(signals(&asked), [libc::SIGINT, libc::SIGKILL]);
        let (record, halt) = judge(Ok(ran), &mux);
        assert_eq!(
            (record.status, record.exit_code),
            (Status::Signaled, Some(137))
        );
        assert_eq!(halt.unwrap().ended_by, Some(EndedBy::Kill));
    }

    #[test]
    fn a_timeout_in_the_middle_of_a_frame_keeps_the_frame_whole() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let agent = thread::spawn(move || {
            read_frame(&mut theirs).unwrap().unwrap();
            // The command is printing when its time is up: the frame's
            // length and its first bytes are out, and the rest follows only
            // after the shim, past its deadline, has sent the signal.
            let mut wire = Vec::new();
            write_frame(&mut wire, &output(1, 1, b"cut by the deadline")).unwrap();
            theirs.write_all_bytes(&wire[..6]);
            let signal = read_frame(&mut theirs).unwrap().unwrap();
            theirs.write_all_bytes(&wire[6..]);
            write_frame(&mut theirs, &exit(1, 143, 15)).unwrap();
            signal
        });
        let mux = mux_over(ours);
        let (ran, out, _) = run_one(
            &mux,
            "midframe",
            Duration::from_millis(200),
            None,
            &mut never(),
        );
        assert_eq!(ran.why, Some(Why::Timeout));
        assert_eq!(out, b"cut by the deadline");
        assert_eq!(
            agent.join().unwrap(),
            Frame::on(
                1,
                Body::ExecSignal(ExecSignal {
                    signal: libc::SIGTERM
                })
            )
        );
    }

    trait WriteAll {
        fn write_all_bytes(&mut self, bytes: &[u8]);
    }

    impl WriteAll for UnixStream {
        fn write_all_bytes(&mut self, bytes: &[u8]) {
            use std::io::Write;
            self.write_all(bytes).unwrap();
        }
    }

    #[test]
    fn a_command_that_floods_its_output_past_its_time_is_still_ended() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let killed = Arc::new(AtomicBool::new(false));
        let listening = {
            let killed = Arc::clone(&killed);
            let mut theirs = theirs.try_clone().unwrap();
            thread::spawn(move || {
                while let Ok(Some(frame)) = read_frame(&mut theirs) {
                    if let Some(Body::ExecSignal(signal)) = frame.body
                        && signal.signal == libc::SIGKILL
                    {
                        killed.store(true, Ordering::SeqCst);
                    }
                }
            })
        };
        // Like `trap "" TERM; exec yes`: full frames without a pause, right
        // through SIGTERM, and an exit only once it is killed.
        let flooding = thread::spawn(move || {
            let chunk = output(1, 1, &[b'y'; 64 * 1024]);
            while !killed.load(Ordering::SeqCst) {
                if write_frame(&mut theirs, &chunk).is_err() {
                    return;
                }
            }
            write_frame(&mut theirs, &exit(1, 137, 9)).unwrap();
        });
        let mux = mux_over(ours);
        let (ran, out, _) = run_one(
            &mux,
            "flood",
            Duration::from_millis(200),
            Some(16),
            &mut never(),
        );
        assert_eq!(ran.why, Some(Why::Timeout));
        assert_eq!(ran.exit.unwrap().signal, 9);
        assert!(ran.stdout_seen >= 64 * 1024);
        assert_eq!(ran.stdout_seen % (64 * 1024), 0);
        assert!(ran.stdout_truncated);
        assert_eq!(out.len(), 16);
        flooding.join().unwrap();
        mux.close();
        listening.join().unwrap();
    }

    #[test]
    fn a_start_the_agent_never_takes_is_a_timeout_without_a_signal() {
        // Nobody reads the other end, so the socket fills partway through
        // a start of nearly a megabyte, and the deadline passes.
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let mux = mux_over(ours);
        let (stream, route) = mux.open(Out::Queue(VecDeque::new()), Sink::nowhere(), None);
        let start = ExecStart {
            argv: vec!["x".repeat(900 * 1024)],
            ..ExecStart::default()
        };
        let ran = run_command(
            &mux,
            stream,
            &route,
            start,
            Duration::from_millis(100),
            &TEST_LADDER,
            &mut never(),
        )
        .unwrap();
        assert_eq!(ran.why, Some(Why::Timeout));
        assert!(ran.exit.is_none() && !ran.started);
        assert!(mux.unhealthy());
        // Nothing was signalled, so nothing was given up on: the record
        // says the agent never took it, not that it outlived SIGKILL.
        let (record, halt) = judge(Ok(ran), &mux);
        assert_eq!(record.status, Status::TimedOut);
        let halt = halt.unwrap();
        assert!(halt.not_taken && !halt.gave_up, "{halt:?}");
    }

    #[test]
    fn a_timeout_too_far_off_to_count_to_is_refused_and_never_panics() {
        let bench = bench("hugetimeout", AgentOptions::default(), true);
        for secs in [0, enclo_ctl::MAX_TIMEOUT_SECS + 1, u64::MAX] {
            let failure = refused(bench.exec(&["echo"], secs));
            assert_eq!(failure.code, Code::InvalidArgument, "{secs}");
            let stream = bench.jobs.submit_stream(StreamRequest {
                helper: None,
                args: Vec::new(),
                argv: Some(vec!["cat".to_owned()]),
                timeout_secs: Some(secs),
            });
            assert_eq!(refused(stream).code, Code::InvalidArgument, "{secs}");
        }
        // Refused before a number or a directory was taken.
        assert!(
            fs::read_dir(bench.dir.join("execs"))
                .unwrap()
                .next()
                .is_none()
        );
        let longest = bench
            .exec(&["echo", "day"], enclo_ctl::MAX_TIMEOUT_SECS)
            .unwrap();
        assert!(done(&longest).succeeded());
        assert_eq!(longest.exec, 1);

        // And the ladder itself, given a time no clock can reach, runs the
        // command as one with no timeout.
        let (mux, _asked) = mux_with_agent(|frame| match frame.body {
            Some(Body::ExecStart(_)) => vec![exit(frame.stream, 0, 0)],
            _ => Vec::new(),
        });
        let (ran, _, _) = run_one(&mux, "forever", Duration::MAX, None, &mut never());
        assert_eq!(ran.exit.unwrap().code, 0);
        assert_eq!(ran.why, None);
    }

    #[test]
    fn an_exec_after_the_sandbox_directory_was_removed_recreates_nothing() {
        let bench = bench("removedsb", AgentOptions::default(), true);
        let sandbox = bench.dir.clone();
        fs::remove_dir_all(&sandbox).unwrap();
        let failure = refused(bench.exec(&["echo"], 5));
        assert_eq!(failure.code, Code::Unavailable, "{}", failure.message);
        assert!(!sandbox.exists(), "the sandbox directory came back");
        // An execs directory that is missing on its own is made again.
        fs::create_dir_all(&sandbox).unwrap();
        let job = bench.exec(&["echo", "back"], 5).unwrap();
        assert!(done(&job).succeeded());
        assert_eq!(bench.stdout_of(job.exec), "back\n");
    }

    #[test]
    fn wait_and_kill_are_answered_while_the_vm_stops() {
        let bench = bench("killstopping", AgentOptions::default(), true);
        let job = bench.exec(&["sleep", "5000"], 10).unwrap();
        bench.jobs.request_shutdown(Reason::Stop, 5000);
        assert_eq!(refused(bench.exec(&["echo"], 5)).code, Code::Conflict);
        assert!(bench.jobs.booted().is_ok());
        let asked = bench
            .jobs
            .kill(
                None,
                Ask {
                    signal: libc::SIGTERM,
                    grace: Duration::from_secs(5),
                },
            )
            .unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(done(&job).ended_by, Some(EndedBy::Kill));

        // A boot that failed still turns them away, with its reason.
        let bench = bench_with(
            "killbootfail",
            AgentOptions::default(),
            false,
            Duration::ZERO,
        );
        bench.jobs.boot_failed("no agent".to_owned());
        assert_eq!(refused(bench.jobs.booted()).code, Code::Unavailable);
    }

    #[test]
    fn the_judge_reads_a_shutdown_and_a_lost_link() {
        let (mux, _asked) = mux_with_agent(|_| Vec::new());
        let ran = |exit: Option<ExecExit>, after_poweroff, link_ended| Ran {
            exit,
            why: None,
            started: true,
            after_poweroff,
            link_ended,
            overrun: false,
            host: Duration::from_millis(5),
            stdout_seen: 1,
            stdout_truncated: false,
            stderr_seen: 0,
            stderr_truncated: false,
        };
        let (record, halt) = judge(Ok(ran(None, false, true)), &mux);
        assert_eq!(record.status, Status::SandboxStopped);
        assert_eq!(halt.unwrap().ended_by, None);
        let killed = ExecExit {
            code: 143,
            signal: 15,
            duration_ns: 0,
        };
        let (record, halt) = judge(Ok(ran(Some(killed.clone()), true, false)), &mux);
        assert_eq!(record.status, Status::SandboxStopped);
        assert_eq!(halt.unwrap().ended_by, Some(EndedBy::Shutdown));
        let (record, halt) = judge(Ok(ran(Some(killed), false, false)), &mux);
        assert_eq!(
            (record.status, record.exit_code),
            (Status::Signaled, Some(143))
        );
        assert!(halt.is_none());
    }

    #[test]
    fn exec_numbers_continue_after_the_highest_directory() {
        let dir = temp_path("numbers");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(next_exec_number(&dir), 1);
        for name in ["1", "2", "17", "junk", "0", ".rm-3"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        assert_eq!(next_exec_number(&dir), 18);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lost_exec_directories_are_finalised_and_finished_ones_are_left() {
        let dir = temp_path("lost");
        let _ = fs::remove_dir_all(&dir);
        for exec in ["1", "2", "3"] {
            fs::create_dir_all(dir.join(exec)).unwrap();
        }
        fs::write(dir.join("2").join(files::RESULT), b"{\"kept\": true}").unwrap();
        assert_eq!(finalise_lost(&dir, "sb_k3m9x2pq"), 2);
        for exec in ["1", "3"] {
            let text = fs::read_to_string(dir.join(exec).join(files::RESULT)).unwrap();
            let record: ExecRecord = serde_json::from_str(&text).unwrap();
            assert_eq!(record.status, Status::Failed);
            assert_eq!(record.exit_code, 125);
            assert_eq!(record.error.as_deref(), Some(enclo_ctl::LOST_TEXT));
            assert_eq!(record.error_code.as_deref(), Some("unavailable"));
            assert_eq!(record.exec.to_string(), exec);
        }
        assert_eq!(
            fs::read(dir.join("2").join(files::RESULT)).unwrap(),
            b"{\"kept\": true}"
        );
        assert_eq!(finalise_lost(&dir, "sb_k3m9x2pq"), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prune_keeps_the_newest_and_the_recent() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(3600);
        let young = now - Duration::from_secs(10);
        let finished = vec![(1, old), (2, old), (3, young), (4, old), (5, old), (6, old)];
        // Keep the newest two, 6 and 5. Of the rest, 3 is too young.
        let mut removed = prune_plan(finished, 2, now, Duration::from_secs(600));
        removed.sort();
        assert_eq!(removed, [1, 2, 4]);
        assert!(prune_plan(vec![(1, old)], 20, now, Duration::from_secs(600)).is_empty());
    }

    #[test]
    fn prune_never_takes_a_running_exec() {
        let dir = temp_path("prune");
        let _ = fs::remove_dir_all(&dir);
        for exec in 1..=4 {
            let exec_dir = dir.join(exec.to_string());
            fs::create_dir_all(&exec_dir).unwrap();
            if exec != 2 {
                fs::write(exec_dir.join(files::RESULT), b"{}").unwrap();
            }
        }
        // 3 has a result but still runs: its record is written before it
        // leaves the table. 2 has no result yet.
        let finished = finished_execs(&dir, &[3]);
        let mut execs: Vec<u64> = finished.iter().map(|(e, _)| *e).collect();
        execs.sort();
        assert_eq!(execs, [1, 4]);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A stand-in for the agent that runs several commands at once, by
    /// their first word:
    ///
    /// - `echo WORDS...` prints them and exits 0.
    /// - `exit N` exits with N.
    /// - `sleep MS` exits after MS, or of the first signal.
    /// - `termdeaf` ignores SIGTERM and dies of SIGKILL.
    /// - `deaf` ignores every signal and never exits, not even at the
    ///   power-off: an agent that lost track of it.
    /// - `cat` copies its stdin to its stdout with the credit the protocol
    ///   asks for, and exits at the end of its stdin. It checks that the
    ///   shim never sends more stdin than it was granted. `cat linger MS`
    ///   goes on for MS after the end of its stdin, then prints `done`.
    /// - `flood CHUNKS` prints that many 64 KiB chunks within its credit.
    /// - `stdin-grant N` grants N bytes of stdin at a time, and counts.
    ///
    /// The power-off ends every command but `deaf` with SIGKILL, then says
    /// bye unless told not to, then runs `after_bye`.
    #[derive(Clone, Default)]
    pub struct AgentOptions {
        pub no_bye: bool,
        /// Ignore every signal frame, as an agent that stopped answering.
        pub ignore_signals: bool,
        pub bye_clean: Option<bool>,
        pub after_bye: Option<Arc<dyn Fn() + Send + Sync>>,
        pub capabilities: Option<Vec<String>>,
    }

    #[derive(Default)]
    pub struct AgentLog {
        /// Every frame the shim sent, in order.
        pub frames: Mutex<Vec<Frame>>,
        /// Stdin that arrived beyond the credit granted.
        pub stdin_overrun: AtomicBool,
        pub stdin_bytes: AtomicU64,
    }

    impl AgentLog {
        pub fn kinds(&self) -> Vec<&'static str> {
            lock(&self.frames).iter().map(session::kind).collect()
        }

        pub fn signals_on(&self, stream: u32) -> Vec<i32> {
            lock(&self.frames)
                .iter()
                .filter(|f| f.stream == stream)
                .filter_map(|f| match &f.body {
                    Some(Body::ExecSignal(s)) => Some(s.signal),
                    _ => None,
                })
                .collect()
        }
    }

    enum Input {
        Signal(i32),
        Stdin(Vec<u8>, bool),
        Window(u64),
    }

    type Writer = Arc<Mutex<UnixStream>>;

    fn send(writer: &Writer, frame: &Frame) -> bool {
        write_frame(&mut *lock(writer), frame).is_ok()
    }

    pub fn hello_frame(capabilities: Option<Vec<String>>) -> Frame {
        let capabilities = capabilities.unwrap_or_else(|| {
            [
                capability::EXEC,
                capability::EXEC_MULTI,
                capability::EXEC_SIGNAL,
                capability::EXEC_STDIN,
                capability::POWEROFF_GRACE,
                capability::FS_FREEZE,
                capability::CLOCK,
            ]
            .iter()
            .map(|&c| c.to_owned())
            .collect()
        });
        Frame::control(Body::Hello(Hello {
            protocol: PROTOCOL_VERSION,
            capabilities,
            agent_version: "test".to_owned(),
            agent_start_boot_ns: 0,
            hello_boot_ns: 0,
        }))
    }

    /// Plays the agent on `stream` until the shim hangs up. With `greet`
    /// it says hello first and answers the configure with ready.
    pub fn play_agent(
        stream: UnixStream,
        greet: bool,
        options: AgentOptions,
    ) -> (Arc<AgentLog>, thread::JoinHandle<()>) {
        let log = Arc::new(AgentLog::default());
        let theirs = Arc::clone(&log);
        let handle = thread::spawn(move || agent_loop(stream, greet, &options, &theirs));
        (log, handle)
    }

    fn agent_loop(
        mut reader: UnixStream,
        greet: bool,
        options: &AgentOptions,
        log: &Arc<AgentLog>,
    ) {
        let writer: Writer = Arc::new(Mutex::new(reader.try_clone().unwrap()));
        if greet && !send(&writer, &hello_frame(options.capabilities.clone())) {
            return;
        }
        let commands: Arc<Mutex<HashMap<u32, std::sync::mpsc::Sender<Input>>>> = Arc::default();
        let deaf: Arc<Mutex<Vec<u32>>> = Arc::default();
        let mut frozen_until: Option<Instant> = None;
        while let Ok(Some(frame)) = read_frame(&mut reader) {
            lock(&log.frames).push(frame.clone());
            let stream = frame.stream;
            match frame.body {
                Some(Body::Configure(_)) => {
                    send(
                        &writer,
                        &Frame::control(Body::Ready(Ready {
                            kernel_release: "6.12-test".to_owned(),
                            ..Ready::default()
                        })),
                    );
                }
                Some(Body::ExecStart(start)) => {
                    let (tx, rx) = channel();
                    lock(&commands).insert(stream, tx);
                    let (writer, commands, deaf, log) = (
                        Arc::clone(&writer),
                        Arc::clone(&commands),
                        Arc::clone(&deaf),
                        Arc::clone(log),
                    );
                    let ignore = options.ignore_signals;
                    thread::spawn(move || {
                        let code = command(&writer, stream, &start, &rx, ignore, &deaf, &log);
                        if let Some((code, signal)) = code {
                            // Removed before the exit goes out, as the real
                            // agent frees the stream first.
                            lock(&commands).remove(&stream);
                            send(
                                &writer,
                                &Frame::on(
                                    stream,
                                    Body::ExecExit(ExecExit {
                                        code,
                                        signal,
                                        duration_ns: 1,
                                    }),
                                ),
                            );
                        }
                    });
                }
                Some(Body::ExecSignal(signal)) if !options.ignore_signals => {
                    if let Some(tx) = lock(&commands).get(&stream) {
                        let _ = tx.send(Input::Signal(signal.signal));
                    }
                }
                Some(Body::ExecStdin(stdin)) => {
                    log.stdin_bytes
                        .fetch_add(stdin.data.len() as u64, Ordering::SeqCst);
                    if let Some(tx) = lock(&commands).get(&stream) {
                        let _ = tx.send(Input::Stdin(stdin.data, stdin.eof));
                    }
                }
                Some(Body::ExecWindow(window)) => {
                    if let Some(tx) = lock(&commands).get(&stream) {
                        let _ = tx.send(Input::Window(window.bytes));
                    }
                }
                Some(Body::FsFreeze(freeze)) => {
                    frozen_until =
                        Some(Instant::now() + Duration::from_millis(freeze.timeout_ms.into()));
                    send(
                        &writer,
                        &Frame::control(Body::FsState(FsState {
                            frozen: true,
                            ..FsState::default()
                        })),
                    );
                }
                Some(Body::FsThaw(_)) => {
                    let auto_thawed = frozen_until.is_some_and(|until| Instant::now() >= until);
                    frozen_until = None;
                    send(
                        &writer,
                        &Frame::control(Body::FsState(FsState {
                            frozen: false,
                            auto_thawed,
                            error: String::new(),
                        })),
                    );
                }
                Some(Body::Poweroff(_)) => {
                    if options.no_bye {
                        continue;
                    }
                    let running: Vec<(u32, std::sync::mpsc::Sender<Input>)> = lock(&commands)
                        .iter()
                        .map(|(s, tx)| (*s, tx.clone()))
                        .collect();
                    for (stream, tx) in running {
                        if lock(&deaf).contains(&stream) {
                            continue;
                        }
                        let _ = tx.send(Input::Signal(libc::SIGKILL));
                    }
                    // Every exit goes out before the bye.
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while lock(&commands).len() > lock(&deaf).len() && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(2));
                    }
                    send(
                        &writer,
                        &Frame::control(Body::Bye(Bye {
                            clean: options.bye_clean.unwrap_or(true),
                            detail: String::new(),
                        })),
                    );
                    if let Some(after) = &options.after_bye {
                        after();
                    }
                }
                _ => {}
            }
        }
    }

    /// One command of the stand-in agent. Returns its exit code and signal,
    /// or `None` for a command that never exits.
    fn command(
        writer: &Writer,
        stream: u32,
        start: &ExecStart,
        input: &Receiver<Input>,
        ignore_signals: bool,
        deaf: &Mutex<Vec<u32>>,
        log: &AgentLog,
    ) -> Option<(i32, i32)> {
        let words = if start.helper.is_empty() {
            start.argv.clone()
        } else {
            let mut words = vec![start.helper.clone()];
            words.extend(start.argv.iter().cloned());
            words
        };
        let word = words.first().map(String::as_str).unwrap_or("");
        let arg = |i: usize| {
            words
                .get(i)
                .and_then(|w| w.parse::<u64>().ok())
                .unwrap_or(0)
        };
        let print = |fd: u32, data: &[u8]| {
            send(
                writer,
                &Frame::on(
                    stream,
                    Body::ExecOutput(ExecOutput {
                        fd,
                        data: data.to_vec(),
                    }),
                ),
            )
        };
        let killed = |signal: i32| Some((128 + signal, signal));
        match word {
            "echo" => {
                print(1, format!("{}\n", words[1..].join(" ")).as_bytes());
                Some((0, 0))
            }
            "exit" => Some((arg(1) as i32, 0)),
            "sleep" => match input.recv_timeout(Duration::from_millis(arg(1))) {
                Ok(Input::Signal(signal)) => killed(signal),
                _ => Some((0, 0)),
            },
            "termdeaf" => loop {
                match input.recv() {
                    Ok(Input::Signal(libc::SIGKILL)) => return killed(libc::SIGKILL),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            },
            "deaf" => {
                lock(deaf).push(stream);
                loop {
                    if input.recv().is_err() {
                        return None;
                    }
                }
            }
            "cat" | "stdin-grant" => {
                let grant = if word == "cat" { STREAM_WINDOW } else { arg(1) };
                let mut credit = grant;
                let mut out_credit = start.out_window;
                let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
                let window = |bytes| {
                    send(
                        writer,
                        &Frame::on(stream, Body::ExecWindow(ExecWindow { bytes })),
                    )
                };
                window(grant);
                let mut consumed = 0;
                let mut eof = false;
                let mut received = 0u64;
                loop {
                    // Output within its credit, when the stream has one.
                    while let Some(chunk) = pending.front() {
                        if start.out_window > 0 && (chunk.len() as u64) > out_credit {
                            break;
                        }
                        if start.out_window > 0 {
                            out_credit -= chunk.len() as u64;
                        }
                        let chunk = pending.pop_front().unwrap();
                        if word == "cat" {
                            print(1, &chunk);
                        }
                    }
                    if eof && pending.is_empty() {
                        if word == "stdin-grant" {
                            print(1, received.to_string().as_bytes());
                        }
                        if words.get(1).map(String::as_str) == Some("linger") {
                            let until = Instant::now() + Duration::from_millis(arg(2));
                            loop {
                                let left = until.saturating_duration_since(Instant::now());
                                match input.recv_timeout(left) {
                                    Ok(Input::Signal(signal)) => return killed(signal),
                                    Ok(_) => {}
                                    Err(RecvTimeoutError::Timeout) => break,
                                    Err(RecvTimeoutError::Disconnected) => return None,
                                }
                            }
                            print(1, b"done\n");
                        }
                        return Some((0, 0));
                    }
                    match input.recv() {
                        Ok(Input::Stdin(data, end)) => {
                            let len = data.len() as u64;
                            received += len;
                            if len > credit {
                                log.stdin_overrun.store(true, Ordering::SeqCst);
                            }
                            credit = credit.saturating_sub(len);
                            consumed += len;
                            if !data.is_empty() {
                                pending.push_back(data);
                            }
                            eof |= end;
                            if consumed >= grant.max(4) / 4 {
                                credit += consumed;
                                window(consumed);
                                consumed = 0;
                            }
                        }
                        Ok(Input::Window(bytes)) => out_credit = out_credit.saturating_add(bytes),
                        Ok(Input::Signal(signal)) if !ignore_signals => return killed(signal),
                        Ok(Input::Signal(_)) => {}
                        Err(_) => return None,
                    }
                }
            }
            "flood" => {
                let mut credit = start.out_window;
                let mut left = arg(1);
                let chunk = vec![b'f'; 64 * 1024];
                while left > 0 {
                    if start.out_window == 0 || credit >= chunk.len() as u64 {
                        credit = credit.saturating_sub(chunk.len() as u64);
                        print(1, &chunk);
                        left -= 1;
                        continue;
                    }
                    match input.recv() {
                        Ok(Input::Window(bytes)) => credit += bytes,
                        Ok(Input::Signal(signal)) => return killed(signal),
                        Ok(_) => {}
                        Err(_) => return None,
                    }
                }
                Some((0, 0))
            }
            _ => {
                print(2, format!("no such stand-in command: {word}\n").as_bytes());
                Some((127, 0))
            }
        }
    }

    /// A `Jobs` in a fresh directory, over a stand-in agent.
    pub struct Bench {
        pub jobs: Arc<Jobs>,
        pub dir: PathBuf,
        pub log: Arc<AgentLog>,
        pub now: Arc<Mutex<Instant>>,
        pub free: Arc<AtomicU64>,
        /// The shim's end of the link, until the bench is told it is up.
        pending: Mutex<Option<UnixStream>>,
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            if let Some(mux) = self.jobs.mux() {
                mux.close();
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    pub fn bench(name: &str, options: AgentOptions, serve: bool) -> Bench {
        bench_with(name, options, serve, Duration::from_secs(60))
    }

    pub fn bench_with(
        name: &str,
        options: AgentOptions,
        serve: bool,
        idle_timeout: Duration,
    ) -> Bench {
        let dir = PathBuf::from(format!("/tmp/enclo-jobs-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("execs")).unwrap();
        let now = Arc::new(Mutex::new(Instant::now()));
        let free = Arc::new(AtomicU64::new(u64::MAX));
        let config = Config {
            sandbox: "sb_k3m9x2pq".to_owned(),
            execs_dir: dir.join("execs"),
            used_file: dir.join("used"),
            max_execs: 32,
            keep_execs: 20,
            kill_grace: TEST_LADDER.kill_grace,
            give_up: TEST_LADDER.give_up,
            min_free_bytes: 64 << 20,
            idle_timeout,
            prune_age: Duration::from_secs(600),
        };
        let clock_now = Arc::clone(&now);
        let free_now = Arc::clone(&free);
        let jobs = Jobs::new(
            config,
            1,
            Facts::default(),
            Arc::new(move || *lock(&clock_now)),
            Box::new(move || Ok(free_now.load(Ordering::SeqCst))),
        );
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (log, _agent) = play_agent(theirs, false, options);
        let bench = Bench {
            jobs,
            dir,
            log,
            now,
            free,
            pending: Mutex::new(Some(ours)),
        };
        if serve {
            bench.go_serving();
        }
        bench
    }

    impl Bench {
        pub fn go_serving(&self) {
            let ours = lock(&self.pending).take().expect("already serving");
            self.jobs.serving(mux_over(ours), 120.0);
        }

        pub fn exec(&self, argv: &[&str], timeout_secs: u64) -> Result<Arc<Job>, Failure> {
            self.jobs
                .submit(ExecRequest {
                    commands: vec![CtlCommand {
                        argv: argv.iter().map(|w| w.to_string()).collect(),
                        env: Vec::new(),
                        cwd: String::new(),
                        user: String::new(),
                        timeout_secs,
                    }],
                    stop_on_failure: false,
                    output_limit_bytes: None,
                    kill_grace_ms: None,
                })
                .map(|(job, _)| job)
        }

        pub fn stdout_of(&self, exec: u64) -> String {
            fs::read_to_string(
                self.dir
                    .join("execs")
                    .join(exec.to_string())
                    .join(files::STDOUT),
            )
            .unwrap()
        }

        pub fn result_of(&self, exec: u64) -> ExecRecord {
            let text = fs::read_to_string(
                self.dir
                    .join("execs")
                    .join(exec.to_string())
                    .join(files::RESULT),
            )
            .unwrap();
            serde_json::from_str(&text).unwrap()
        }
    }

    /// The refusal of a request that was meant to be refused.
    pub fn refused<T>(result: Result<T, Failure>) -> Failure {
        match result {
            Ok(_) => panic!("the request was accepted"),
            Err(failure) => failure,
        }
    }

    fn done(job: &Job) -> ExecRecord {
        job.wait_done(Instant::now() + Duration::from_secs(5))
            .expect("the job never finished")
    }

    #[test]
    fn two_execs_at_once_keep_their_outputs_apart() {
        let bench = bench("two", AgentOptions::default(), true);
        let slow = bench.exec(&["sleep", "300"], 10).unwrap();
        let quick = bench.exec(&["echo", "second"], 10).unwrap();
        let started = Instant::now();
        let quick_record = done(&quick);
        // The second finished while the first still ran.
        assert!(started.elapsed() < Duration::from_millis(250));
        assert!(slow.done().is_none());
        let slow_record = done(&slow);
        assert!(quick_record.succeeded() && slow_record.succeeded());
        assert_eq!(bench.stdout_of(quick.exec), "second\n");
        assert_eq!(bench.stdout_of(slow.exec), "");
        assert_eq!(bench.result_of(quick.exec), quick_record);
        // Each command had its own stream. Each job's thread sends its own
        // start, so on a slow host the second can reach the agent first.
        let mut starts: Vec<u32> = lock(&bench.log.frames)
            .iter()
            .filter(|f| matches!(f.body, Some(Body::ExecStart(_))))
            .map(|f| f.stream)
            .collect();
        starts.sort_unstable();
        assert_eq!(starts, [1, 2]);
    }

    #[test]
    fn a_timeout_sends_term_then_kill_and_the_jobs_keep_going() {
        let bench = bench("timeout", AgentOptions::default(), true);
        let job = bench.exec(&["termdeaf"], 1).unwrap();
        let record = done(&job);
        assert_eq!((record.status, record.exit_code), (Status::TimedOut, 124));
        assert!(record.timed_out);
        assert_eq!(record.ended_by, Some(EndedBy::Timeout));
        assert_eq!(bench.log.signals_on(1), [libc::SIGTERM, libc::SIGKILL]);
        // And the next one runs.
        let next = bench.exec(&["echo", "after"], 10).unwrap();
        assert!(done(&next).succeeded());
        assert_eq!(bench.jobs.phase(), Phase::Serving);
    }

    #[test]
    fn an_agent_that_answers_neither_signal_sets_unhealthy_and_the_record_is_still_written() {
        let options = AgentOptions {
            ignore_signals: true,
            ..AgentOptions::default()
        };
        let bench = bench("deaf", options, true);
        let job = bench.exec(&["deaf"], 1).unwrap();
        let record = done(&job);
        assert_eq!(record.status, Status::TimedOut);
        assert!(bench.jobs.status().unhealthy);
        assert_eq!(bench.result_of(job.exec), record);
        assert!(bench.jobs.job(job.exec).is_none());
    }

    #[test]
    fn a_kill_of_one_exec_leaves_another() {
        let bench = bench("kill", AgentOptions::default(), true);
        let first = bench.exec(&["sleep", "5000"], 10).unwrap();
        let second = bench.exec(&["sleep", "400"], 10).unwrap();
        let asked = bench
            .jobs
            .kill(
                Some(first.exec),
                Ask {
                    signal: libc::SIGTERM,
                    grace: Duration::from_secs(5),
                },
            )
            .unwrap();
        assert_eq!(asked.len(), 1);
        let killed = done(&first);
        assert_eq!((killed.status, killed.exit_code), (Status::Signaled, 143));
        assert_eq!(killed.ended_by, Some(EndedBy::Kill));
        assert!(second.done().is_none(), "the other exec was ended too");
        assert!(done(&second).succeeded());
        // A number that is not running is not found.
        let err = bench.jobs.kill(
            Some(99),
            Ask {
                signal: 15,
                grace: Duration::ZERO,
            },
        );
        assert_eq!(refused(err).code, Code::NotFound);
    }

    #[test]
    fn an_exec_during_the_boot_is_answered_after_ready() {
        let bench = bench("booting", AgentOptions::default(), false);
        let jobs = Arc::clone(&bench.jobs);
        let (tx, rx) = channel();
        thread::spawn(move || {
            let request = ExecRequest {
                commands: vec![CtlCommand {
                    argv: vec!["echo".into(), "hi".into()],
                    env: Vec::new(),
                    cwd: String::new(),
                    user: String::new(),
                    timeout_secs: 5,
                }],
                stop_on_failure: false,
                output_limit_bytes: None,
                kill_grace_ms: None,
            };
            tx.send(jobs.submit(request).map(|(job, boot)| (job.exec, boot)))
                .unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        bench.go_serving();
        let (exec, boot_ms) = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(exec, 1);
        // The first job of a VM's life carries the boot, and only it.
        assert_eq!(boot_ms, Some(120.0));
        let later = bench.jobs.submit(ExecRequest {
            commands: vec![CtlCommand {
                argv: vec!["echo".into()],
                env: Vec::new(),
                cwd: String::new(),
                user: String::new(),
                timeout_secs: 5,
            }],
            stop_on_failure: false,
            output_limit_bytes: None,
            kill_grace_ms: None,
        });
        assert_eq!(later.unwrap().1, None);
    }

    #[test]
    fn a_boot_failure_answers_the_waiters_with_unavailable() {
        let bench = bench("bootfail", AgentOptions::default(), false);
        let jobs = Arc::clone(&bench.jobs);
        let waiter = thread::spawn(move || jobs.ready());
        thread::sleep(Duration::from_millis(50));
        bench
            .jobs
            .boot_failed("the agent did not connect within 30s".to_owned());
        let failure = waiter.join().unwrap().unwrap_err();
        assert_eq!(failure.code, Code::Unavailable);
        assert!(
            failure.message.contains("did not connect"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn a_vm_that_dies_during_the_boot_leaves_its_waiters_to_the_boot() {
        let bench = bench("diedbooting", AgentOptions::default(), false);
        let jobs = Arc::clone(&bench.jobs);
        let waiter = thread::spawn(move || jobs.ready());
        thread::sleep(Duration::from_millis(50));
        bench.jobs.request_shutdown(Reason::VmDied, 0);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(bench.jobs.phase(), Phase::Booting);
        bench.jobs.boot_failed("the VM process failed".to_owned());
        assert_eq!(waiter.join().unwrap().unwrap_err().code, Code::Unavailable);

        // And when the boot got through first, the shutdown still follows
        // with nothing new let in.
        let bench = bench_with("diedready", AgentOptions::default(), false, Duration::ZERO);
        bench.jobs.request_shutdown(Reason::Guest, 0);
        bench.go_serving();
        assert_eq!(bench.jobs.phase(), Phase::Stopping);
        assert_eq!(refused(bench.exec(&["echo"], 5)).code, Code::Conflict);
    }

    #[test]
    fn a_shutdown_if_idle_is_refused_while_a_command_runs() {
        let bench = bench("ifidle", AgentOptions::default(), true);
        let job = bench.exec(&["sleep", "5000"], 10).unwrap();
        assert_eq!(
            bench.jobs.request_shutdown_if_idle(Reason::Remove, 0),
            Err(1)
        );
        // Nothing changed: the sandbox still takes commands.
        assert_eq!(bench.jobs.end(), None);
        assert_eq!(bench.jobs.phase(), Phase::Serving);
        bench
            .jobs
            .kill(
                Some(job.exec),
                Ask {
                    signal: libc::SIGKILL,
                    grace: Duration::ZERO,
                },
            )
            .unwrap();
        done(&job);
        assert_eq!(
            bench.jobs.request_shutdown_if_idle(Reason::Remove, 0),
            Ok(())
        );
        assert_eq!(bench.jobs.phase(), Phase::Stopping);

        // A shutdown already under way is joined, whatever runs.
        let bench = bench_with("ifidlejoin", AgentOptions::default(), true, Duration::ZERO);
        let _job = bench.exec(&["sleep", "5000"], 10).unwrap();
        bench.jobs.request_shutdown(Reason::Stop, 5000);
        assert_eq!(
            bench.jobs.request_shutdown_if_idle(Reason::Remove, 0),
            Ok(())
        );
    }

    #[test]
    fn an_exec_while_stopping_gets_conflict_with_retry() {
        let bench = bench("stopping", AgentOptions::default(), true);
        bench.jobs.request_shutdown(Reason::Stop, 5000);
        let failure = refused(bench.exec(&["echo"], 5));
        assert_eq!(failure.code, Code::Conflict);
        assert!(failure.retry);
        // The first request decides the reason.
        bench.jobs.request_shutdown(Reason::Idle, 0);
        assert_eq!(
            bench.jobs.end(),
            Some(End {
                reason: Reason::Stop,
                grace_ms: 5000
            })
        );
    }

    #[test]
    fn an_exec_after_a_served_vm_is_gone_gets_conflict_with_retry_and_a_failed_boot_does_not() {
        // The last moment of a shutdown: the VM is down and the process has
        // not exited yet. A client told to retry finds the lock free next.
        let served = bench("gone", AgentOptions::default(), true);
        served.jobs.request_shutdown(Reason::Stop, 5000);
        served.jobs.gone(ShutdownReply {
            clean: true,
            forced: false,
            detail: String::new(),
        });
        let failure = refused(served.exec(&["echo"], 5));
        assert_eq!(failure.code, Code::Conflict);
        assert!(failure.retry);

        let failed = bench("gone-boot", AgentOptions::default(), false);
        failed
            .jobs
            .boot_failed("the agent never dialled in".to_owned());
        let failure = refused(failed.exec(&["echo"], 5));
        assert_eq!(failure.code, Code::Unavailable);
        assert!(!failure.retry);
        assert!(
            failure.message.contains("never dialled in"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn the_33rd_exec_gets_quota_exceeded() {
        let bench = bench("quota", AgentOptions::default(), true);
        let running: Vec<Arc<Job>> = (0..32)
            .map(|_| bench.exec(&["sleep", "1000"], 10).unwrap())
            .collect();
        let failure = refused(bench.exec(&["echo"], 5));
        assert_eq!(failure.code, Code::QuotaExceeded);
        // Once one ends there is room again.
        running[0].request_kill(Ask {
            signal: libc::SIGKILL,
            grace: Duration::ZERO,
        });
        done(&running[0]);
        assert!(bench.exec(&["echo"], 5).is_ok());
    }

    #[test]
    fn too_little_room_on_the_host_refuses_an_exec() {
        let bench = bench("full", AgentOptions::default(), true);
        bench.free.store(10 << 20, Ordering::SeqCst);
        let failure = refused(bench.exec(&["echo"], 5));
        assert_eq!(failure.code, Code::InsufficientStorage);
    }

    #[test]
    fn the_idle_timer_fires_only_with_nothing_running_or_held() {
        let bench = bench("idle", AgentOptions::default(), true);
        let start = *lock(&bench.now);
        let idle = bench.jobs.config.idle_timeout;
        assert!(
            !bench
                .jobs
                .idle_check(start + idle - Duration::from_millis(1))
        );
        // A running job keeps it up however long it runs.
        let job = bench.exec(&["sleep", "300"], 10).unwrap();
        assert!(!bench.jobs.idle_check(start + idle * 10));
        // The job's end counts as activity, at the clock's now.
        *lock(&bench.now) = start + idle * 10;
        done(&job);
        bench.jobs.wait_idle(Duration::from_secs(5));
        assert!(!bench.jobs.idle_check(start + idle * 10));
        // A freeze holds it up too.
        bench.jobs.begin_freeze(Duration::from_secs(1)).unwrap();
        assert!(!bench.jobs.idle_check(start + idle * 30));
        bench.jobs.end_freeze();
        assert!(bench.jobs.idle_check(start + idle * 11));
        assert_eq!(
            bench.jobs.end(),
            Some(End {
                reason: Reason::Idle,
                grace_ms: 5000
            })
        );
        assert_eq!(bench.jobs.phase(), Phase::Stopping);
    }

    #[test]
    fn the_time_to_live_stops_the_vm_by_the_wall_clock_even_with_work_running() {
        let bench = bench("deadline", AgentOptions::default(), true);
        let _job = bench.exec(&["sleep", "300"], 10).unwrap();
        let at = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        assert!(!bench.jobs.deadline_check(at), "no deadline is set");
        bench.jobs.set_deadline(Some(2_000_000_001));
        assert!(!bench.jobs.deadline_check(at));
        assert!(bench.jobs.deadline_check(at + Duration::from_secs(1)));
        assert_eq!(
            bench.jobs.end(),
            Some(End {
                reason: Reason::Expired,
                grace_ms: 5000
            })
        );
        // Once it is stopping, the check asks for nothing more.
        assert!(!bench.jobs.deadline_check(at + Duration::from_secs(9)));
    }

    #[test]
    fn an_idle_timeout_of_zero_never_fires() {
        let bench = bench_with("idle0", AgentOptions::default(), true, Duration::ZERO);
        let later = *lock(&bench.now) + Duration::from_secs(1 << 30);
        assert!(!bench.jobs.idle_check(later));
        assert_eq!(bench.jobs.phase(), Phase::Serving);
    }

    #[test]
    fn an_exec_accepted_in_the_same_instant_as_the_idle_check_wins() {
        let bench = bench("race", AgentOptions::default(), true);
        let idle = bench.jobs.config.idle_timeout;
        // The clock stands at the moment the timeout passes. The exec is
        // registered first, under the same lock the check takes, and the
        // check then finds a job and fires not.
        *lock(&bench.now) += idle;
        let job = bench.exec(&["sleep", "100"], 5).unwrap();
        assert!(!bench.jobs.idle_check(*lock(&bench.now)));
        done(&job);
        bench.jobs.wait_idle(Duration::from_secs(5));
        // The job's end was at the same instant, so the VM is not idle yet.
        assert!(!bench.jobs.idle_check(*lock(&bench.now)));
        // And when the check wins, the exec is the one turned away.
        assert!(bench.jobs.idle_check(*lock(&bench.now) + idle));
        assert_eq!(refused(bench.exec(&["echo"], 5)).code, Code::Conflict);
    }

    #[test]
    fn a_freeze_is_held_by_one_connection_and_its_timeout_shows() {
        let bench = bench("freeze", AgentOptions::default(), true);
        let mux = bench.jobs.begin_freeze(Duration::from_millis(100)).unwrap();
        assert!(mux.freeze(100).unwrap().frozen);
        assert!(bench.jobs.status().frozen);
        let second = refused(bench.jobs.begin_freeze(Duration::from_secs(1)));
        assert_eq!((second.code, second.retry), (Code::Conflict, true));
        bench
            .jobs
            .freeze_check(*lock(&bench.now) + Duration::from_millis(100));
        assert!(!bench.jobs.status().frozen);
        assert!(!bench.jobs.end_freeze(), "a freeze past its time was held");

        bench.jobs.begin_freeze(Duration::from_secs(10)).unwrap();
        assert!(bench.jobs.thaw_for_shutdown());
        assert!(bench.jobs.thawed_by_shutdown());
        assert!(!bench.jobs.end_freeze());
        bench.jobs.begin_freeze(Duration::from_secs(10)).unwrap();
        assert!(bench.jobs.end_freeze());
    }

    #[test]
    fn a_request_and_its_files_are_written_before_the_reply_and_kept_private() {
        use std::os::unix::fs::PermissionsExt;
        let bench = bench("files", AgentOptions::default(), true);
        let secret = "x".repeat(1000);
        let job = bench
            .jobs
            .submit(ExecRequest {
                commands: vec![CtlCommand {
                    argv: vec!["sleep".into(), "100".into(), secret],
                    env: vec!["TOKEN=hunter2".into()],
                    cwd: "/root".into(),
                    user: String::new(),
                    timeout_secs: 7,
                }],
                stop_on_failure: false,
                output_limit_bytes: None,
                kill_grace_ms: None,
            })
            .unwrap()
            .0;
        let dir = bench.dir.join("execs").join(job.exec.to_string());
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        for name in [files::REQUEST, files::STDOUT, files::STDERR] {
            assert_eq!(mode(&dir.join(name)), 0o600, "{name}");
        }
        let text = fs::read_to_string(dir.join(files::REQUEST)).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        let record: RequestRecord = serde_json::from_str(&text).unwrap();
        assert_eq!(record.kind, ExecKind::Exec);
        assert_eq!(record.commands[0].cwd, "/root");
        assert!(record.commands[0].argv[2].contains("[1000 bytes in all]"));
        assert!(bench.dir.join("used").exists());
        done(&job);
    }

    #[test]
    fn stop_on_failure_leaves_the_rest_not_run() {
        let bench = bench("halt", AgentOptions::default(), true);
        let command = |argv: &[&str]| CtlCommand {
            argv: argv.iter().map(|w| w.to_string()).collect(),
            env: Vec::new(),
            cwd: String::new(),
            user: String::new(),
            timeout_secs: 5,
        };
        let job = bench
            .jobs
            .submit(ExecRequest {
                commands: vec![
                    command(&["echo", "one"]),
                    command(&["exit", "4"]),
                    command(&["echo", "three"]),
                ],
                stop_on_failure: true,
                output_limit_bytes: None,
                kill_grace_ms: None,
            })
            .unwrap()
            .0;
        let record = done(&job);
        assert_eq!(record.exit_code, 4);
        let statuses: Vec<Status> = record.commands.iter().map(|c| c.status).collect();
        assert_eq!(statuses, [Status::Exited, Status::Exited, Status::NotRun]);
        assert_eq!(bench.stdout_of(job.exec), "one\n");
    }

    #[test]
    fn a_stream_echoes_and_stdin_never_exceeds_the_credit() {
        let bench = bench("stream", AgentOptions::default(), true);
        let io = bench
            .jobs
            .submit_stream(StreamRequest {
                helper: None,
                args: Vec::new(),
                // A grant of 1000 bytes at a time, far less than a frame.
                argv: Some(vec!["stdin-grant".into(), "1000".into()]),
                timeout_secs: Some(10),
            })
            .unwrap();
        let mux = bench.jobs.mux().unwrap();
        let data = vec![b'd'; 20_000];
        feed_stdin(&mux, &io, &data);
        let record = done(&io.job);
        assert!(record.succeeded(), "{record:?}");
        let out: Vec<u8> = match &io.route.lock().stdout {
            Out::Queue(queue) => queue.iter().flatten().copied().collect(),
            Out::Sink(_) => unreachable!(),
        };
        assert_eq!(out, b"20000");
        assert!(!bench.log.stdin_overrun.load(Ordering::SeqCst));
        assert_eq!(bench.log.stdin_bytes.load(Ordering::SeqCst), 20_000);
    }

    /// Sends `data` as a stream's stdin the way the control connection
    /// does: only within the credit the agent granted.
    fn feed_stdin(mux: &Mux, io: &StreamIo, data: &[u8]) {
        let mut sent = 0;
        while sent < data.len() {
            let mut state = io.route.lock();
            let deadline = Instant::now() + Duration::from_secs(5);
            while state.stdin_credit == 0 {
                assert!(Instant::now() < deadline, "no credit came");
                state = wait_until(&io.route.changed, state, deadline);
            }
            let n = (state.stdin_credit as usize)
                .min(data.len() - sent)
                .min(enclo_proto::MAX_OUTPUT_CHUNK);
            state.stdin_credit -= n as u64;
            drop(state);
            mux.stdin(io.stream, &data[sent..sent + n], false).unwrap();
            sent += n;
        }
        mux.stdin(io.stream, &[], true).unwrap();
    }

    #[test]
    fn a_helper_needs_the_capability() {
        let bench = bench("helper", AgentOptions::default(), true);
        let failure = refused(bench.jobs.submit_stream(StreamRequest {
            helper: Some("tar-in".into()),
            args: vec!["/root".into()],
            argv: None,
            timeout_secs: None,
        }));
        assert_eq!(failure.code, Code::NotSupported);
        let failure = refused(bench.jobs.submit_stream(StreamRequest {
            helper: Some("tar-in".into()),
            args: Vec::new(),
            argv: Some(vec!["cat".into()]),
            timeout_secs: None,
        }));
        assert_eq!(failure.code, Code::InvalidArgument);
    }
}
