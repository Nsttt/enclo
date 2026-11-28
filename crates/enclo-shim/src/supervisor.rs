//! The supervisor: the process that looks after one sandbox's VM from the
//! outside.
//!
//! libkrun ends the process it runs in with `_exit` when the guest stops,
//! and has no call that stops a guest. So the VM gets a process to itself,
//! `enclo-shim vm`, and everything that has to outlive the guest or to act
//! on it lives here: the agent socket and the session on it, the network
//! stack, the console capture, and the report. This process starts the VM
//! process, waits for it, and ends it if it does not end by itself.
//!
//! The two are tied together in both directions. The supervisor watches its
//! child, so a VM that dies is known at once, whatever the agent's socket
//! says. The child holds the read end of a pipe whose write end only the
//! supervisor has, the lifeline, so a supervisor that dies is known to the
//! child too. In between, a supervisor that is told to stop powers the guest
//! off first, and a supervisor that is killed leaves an agent that sees its
//! connection close and unmounts by itself.
//!
//! What this file leaves out: a VM that stays up between commands. `run`
//! boots, runs the spec's commands, powers off and reports.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::net::SocketAddrV4;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use enclo_net::{Egress, StackConfig, StatsSnapshot};
use enclo_proto::Bye;
use serde_json::json;

use crate::console;
use crate::session::{self, Boot, ExecResult, Flag, Outcome, Session};
use crate::spec::{EgressSpec, Spec};
use crate::vm::{LIFELINE_ENV, NET_ENV};
use crate::{
    AGENT_SOCKET, CONSOLE_LOG, CONSOLE_PIPE, ENTER_MARK, EXIT_GUEST_STOPPED, REPORT,
    print_console_tail,
};

/// A locally administered address. Nothing outside the two processes of
/// this sandbox sees it.
const GATEWAY_MAC: [u8; 6] = [0x02, 0x45, 0x4e, 0x43, 0x4c, 0x01];

const DNS_PORT: u16 = 53;

/// How long the guest's processes get between SIGTERM and SIGKILL when a
/// run ends. A run that ended normally has left at most background
/// processes, and most of them go at once.
const POWEROFF_GRACE_MS: u32 = 5000;

/// Words put in front of the VM process's command line, split at white
/// space. `scripts/seatbelt-spike.sh` uses it to run that one process under
/// a sandbox profile. Nothing else sets it.
const VM_PREFIX_ENV: &str = "ENCLO_SHIM_VM_PREFIX";

/// How long each wait of the shim may last before it stops waiting.
pub struct Deadlines {
    /// For the agent to report ready, when the spec names no time itself.
    pub boot: Duration,
    /// For the agent to sync and unmount, on top of the grace it gives the
    /// guest's processes.
    pub poweroff: Duration,
    /// For the VM process to end once the guest was told to stop.
    pub stop: Duration,
    /// For the guest to stop by itself once the supervisor is gone. The VM
    /// process counts this one, since by then nobody else can.
    pub orphan: Duration,
}

impl Default for Deadlines {
    fn default() -> Deadlines {
        Deadlines {
            boot: Duration::from_secs(30),
            poweroff: Duration::from_secs(20),
            stop: Duration::from_secs(10),
            orphan: Duration::from_secs(30),
        }
    }
}

/// Builds the command that becomes the VM process, given the spec's path.
/// A test puts a stand-in there that needs no hypervisor.
pub struct VmLauncher {
    build: Box<dyn Fn(&Path) -> Command>,
}

impl VmLauncher {
    pub fn new(build: impl Fn(&Path) -> Command + 'static) -> VmLauncher {
        VmLauncher {
            build: Box::new(build),
        }
    }

    /// This executable again, as `vm <spec>`, with the spec's path as it
    /// was given. Whoever looks for a sandbox's processes finds both by
    /// that path.
    pub fn this_executable() -> Result<VmLauncher> {
        let exe = env::current_exe().context("locating this executable")?;
        let mut words: Vec<OsString> = env::var(VM_PREFIX_ENV)
            .unwrap_or_default()
            .split_whitespace()
            .map(OsString::from)
            .collect();
        words.push(exe.into_os_string());
        words.push(OsString::from("vm"));
        Ok(VmLauncher::new(move |spec_path| {
            let mut command = Command::new(&words[0]);
            command.args(&words[1..]).arg(spec_path);
            command
        }))
    }
}

/// The VM process just after its start.
struct Launched {
    child: Child,
    /// The lifeline's write end. It is never written to. It is open for as
    /// long as this process lives, and that is all it says.
    lifeline: OwnedFd,
}

/// Starts the VM process with the two descriptors it is meant to have: the
/// read end of a new lifeline and, with a network, its end of the link.
///
/// Every descriptor this process opens is closed by an exec. The two are
/// let through in the child, between the fork and the exec, so that no
/// other child of this process could ever get them.
fn launch(
    launcher: &VmLauncher,
    spec_path: &Path,
    origin: Option<&Path>,
    net: Option<OwnedFd>,
) -> Result<Launched> {
    let (theirs, ours) = session::pipe().context("creating the lifeline")?;
    let mut command = (launcher.build)(spec_path);
    if let Some(origin) = origin {
        // This process has moved into the run directory, and the spec's
        // path may be relative to where it started.
        command.current_dir(origin);
    }
    command.env(LIFELINE_ENV, theirs.as_raw_fd().to_string());
    match &net {
        Some(net) => command.env(NET_ENV, net.as_raw_fd().to_string()),
        None => command.env_remove(NET_ENV),
    };
    let passed = [
        Some(theirs.as_raw_fd()),
        net.as_ref().map(AsRawFd::as_raw_fd),
    ];
    // SAFETY: the closure runs in the forked child before the exec. It
    // calls fcntl, sigemptyset and sigprocmask, which are all safe there,
    // and allocates nothing.
    unsafe {
        command.pre_exec(move || {
            for fd in passed.into_iter().flatten() {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            // The supervisor blocks the signals it waits for, and a mask
            // survives an exec. The child decides for itself.
            let mut none = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut none);
            if libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut()) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().context("starting the VM process")?;
    // `theirs` and `net` close here. The child has its own copies.
    Ok(Launched {
        child,
        lifeline: ours,
    })
}

/// The VM process as the supervisor sees it: running, or ended with a
/// status.
struct Vm {
    pid: libc::pid_t,
    exit: Arc<Exit>,
}

/// How the VM process ended, once it has.
struct Exit {
    status: Mutex<Option<ExitStatus>>,
    changed: Condvar,
}

impl Exit {
    fn lock(&self) -> MutexGuard<'_, Option<ExitStatus>> {
        self.status.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Vm {
    /// Starts the thread that waits for the child. When the child ends it
    /// records the status and raises `gone`.
    fn watch(child: Child, gone: Arc<Flag>) -> Result<Vm> {
        let pid = child.id() as libc::pid_t;
        let exit = Arc::new(Exit {
            status: Mutex::new(None),
            changed: Condvar::new(),
        });
        let vm = Vm {
            pid,
            exit: Arc::clone(&exit),
        };
        let spawned = thread::Builder::new()
            .name("child".to_owned())
            .spawn(move || collect(pid, &exit, &gone));
        if let Err(err) = spawned {
            // Nothing would ever wait for the child, so it must not stay.
            // SAFETY: kill and waitpid take no pointers that outlive them.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            return Err(err).context("starting the thread that waits for the VM process");
        }
        Ok(vm)
    }

    /// Waits for the child to end, for `patience` at most.
    fn wait(&self, patience: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + patience;
        let mut status = self.exit.lock();
        while status.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            status = self
                .exit
                .changed
                .wait_timeout(status, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        *status
    }

    /// Ends the child with SIGKILL if it still runs, and waits for it.
    fn kill(&self) -> ExitStatus {
        let mut status = self.exit.lock();
        if status.is_none() {
            // The child is collected only under this lock, so the number
            // still names it, alive or not, and cannot name anyone else.
            // SAFETY: kill takes no pointers.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
        loop {
            if let Some(status) = *status {
                return status;
            }
            status = self
                .exit
                .changed
                .wait(status)
                .unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// The body of the `child` thread: waits until the VM process has ended and
/// records how.
///
/// It looks first and collects second, with the lock held for the second
/// step. Collecting frees the process id for the kernel to give out again,
/// and [`Vm::kill`] must never signal a number that may have a new owner.
fn collect(pid: libc::pid_t, exit: &Exit, gone: &Flag) {
    loop {
        // SAFETY: `info` is a plain C struct that waitid fills in, and
        // all-zero bytes are a valid value of it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid writes to `info` and keeps no pointer. WNOWAIT
        // leaves the child to be collected below.
        let looked = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let failed = looked == -1;
        if failed && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }

        let mut status = exit.lock();
        let mut raw = 0;
        // With WNOHANG, because macOS also returns from the waitid above
        // for a child that was only stopped. After a waitid that failed
        // there is no reason to think the child has ended, so this waits.
        let options = if failed { 0 } else { libc::WNOHANG };
        // SAFETY: waitpid writes the status to `raw` and keeps no pointer.
        let collected = unsafe { libc::waitpid(pid, &mut raw, options) };
        if collected == 0 {
            drop(status);
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if collected == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        // A child that cannot be waited for is gone as far as anyone can
        // tell, and how it ended is not known. A status of -1 reads as a
        // failure that is neither an exit code nor a signal a process sends.
        *status = Some(ExitStatus::from_raw(if collected == pid {
            raw
        } else {
            -1
        }));
        exit.changed.notify_all();
        drop(status);
        gone.raise();
        return;
    }
}

/// Blocks the signals that ask the supervisor to stop, in this thread and
/// in every thread it starts from here on, and returns them as a set to
/// wait for. It has to be called before the first thread is started: a
/// thread that does not block them would die of one.
fn block_stop_signals() -> io::Result<libc::sigset_t> {
    // SAFETY: the set is a plain C value that sigemptyset initialises, and
    // the calls keep no pointer to it.
    unsafe {
        let mut set = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        match libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) {
            0 => Ok(set),
            errno => Err(io::Error::from_raw_os_error(errno)),
        }
    }
}

/// Starts the `signals` thread, which waits for one of `set` and raises
/// `stop` when it comes. The run then ends as a finished one does: the
/// command in progress is ended, the rest are not run, the guest is powered
/// off, and the report is written.
fn wait_for_stop_signals(
    set: libc::sigset_t,
    stop: Arc<Flag>,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("signals".to_owned())
        .spawn(move || {
            loop {
                let mut signal = 0;
                // SAFETY: sigwait reads the set and writes the number, and
                // keeps neither pointer.
                if unsafe { libc::sigwait(&set, &mut signal) } != 0 {
                    continue;
                }
                if stop.is_raised() {
                    // Already on the way down, and no faster for asking.
                    continue;
                }
                let name = match signal {
                    libc::SIGTERM => "SIGTERM",
                    libc::SIGINT => "SIGINT",
                    libc::SIGHUP => "SIGHUP",
                    _ => "a signal",
                };
                say!("enclo-shim: got {name}, so the run ends here and the guest powers off");
                stop.raise();
            }
        })
}

/// Makes a panic on any thread end the process, after saying what it was.
///
/// The supervisor is crash-only. A thread that died would leave it half
/// alive: a guest without its network, or a session nothing reads. When the
/// process dies the agent unmounts by itself and the lifeline covers the
/// rest, which is a state every reader of a sandbox already handles.
fn abort_on_panic() {
    std::panic::set_hook(Box::new(|panic| {
        let _ = writeln!(io::stderr(), "enclo-shim: {panic}");
        std::process::abort();
    }));
}

/// Where a run happens, apart from what its spec says.
struct Setting<'a> {
    /// The first line of this process's main.
    start: Instant,
    /// The spec's path as it was given on the command line.
    spec_path: &'a Path,
    /// The run directory as this process names it. Empty when the process
    /// has moved into it, which keeps the socket's path short.
    dir: &'a Path,
    /// Where the process was when it started, if it has moved since.
    origin: Option<&'a Path>,
    /// See [`POWEROFF_GRACE_MS`].
    grace_ms: u32,
    /// Raised when the run is asked to end.
    stop: Arc<Flag>,
}

/// The `run` subcommand: boots the VM in a child process, runs the spec's
/// commands, powers the guest off and writes the report.
///
/// The exit code is 0 when every command succeeded and the guest shut down,
/// and 3 when the guest stopped by itself before the run was over. Every
/// other outcome is an error, which the caller turns into 1.
pub fn one_shot(
    start: Instant,
    spec_path: &Path,
    launcher: &VmLauncher,
    deadlines: &Deadlines,
) -> Result<ExitCode> {
    let signals = block_stop_signals().context("blocking the stop signals")?;
    abort_on_panic();
    let stop = Arc::new(Flag::new().context("creating the stop flag")?);
    wait_for_stop_signals(signals, Arc::clone(&stop)).context("starting the signals thread")?;

    let spec = Spec::load(spec_path)?;
    let origin = env::current_dir().ok();
    fs::create_dir_all(&spec.run_dir)
        .with_context(|| format!("creating {}", spec.run_dir.display()))?;
    // Everything in the run directory is addressed by a relative name from
    // here on. That keeps the agent socket's path short: Unix socket paths
    // are limited to about a hundred bytes, and a run directory can be deep.
    env::set_current_dir(&spec.run_dir)
        .with_context(|| format!("entering {}", spec.run_dir.display()))?;

    let setting = Setting {
        start,
        spec_path,
        dir: Path::new(""),
        origin: origin.as_deref(),
        grace_ms: POWEROFF_GRACE_MS,
        stop,
    };
    supervise(&spec, &setting, launcher, deadlines)
}

/// Removes a file that an earlier run may have left under this name.
fn remove_stale(path: &Path, what: &str) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {what}")),
    }
}

/// Starts the network stack and returns it with the VM's end of the link.
fn network(spec: &Spec) -> Result<Option<(enclo_net::Handle, OwnedFd)>> {
    let Some(net) = &spec.network else {
        return Ok(None);
    };
    let (vmm_end, stack_end) = enclo_net::vm_socket_pair().context("creating the net link")?;
    let config = StackConfig {
        gateway: net.gateway,
        prefix_len: net.prefix_len,
        gateway_mac: GATEWAY_MAC,
        dns_upstream: net
            .dns_upstream
            .iter()
            .map(|&ip| SocketAddrV4::new(ip, DNS_PORT))
            .collect(),
        egress: match net.egress {
            EgressSpec::Public => Egress::Public,
            EgressSpec::Open => Egress::Open,
        },
    };
    let stack = enclo_net::spawn(config, stack_end).context("starting the network stack")?;
    Ok(Some((stack, vmm_end)))
}

/// One run from the agent socket to the exit code. `one_shot` is this plus
/// what can only be done once in a process: the signal mask, the panic hook
/// and the move into the run directory.
fn supervise(
    spec: &Spec,
    setting: &Setting,
    launcher: &VmLauncher,
    deadlines: &Deadlines,
) -> Result<ExitCode> {
    // The wall clock at `start`, to measure the VM process's mark against.
    let began = SystemTime::now().checked_sub(setting.start.elapsed());
    let file = |name: &str| setting.dir.join(name);

    // The agent dials out as soon as it starts, so the socket has to be
    // listening before the guest boots.
    remove_stale(&file(AGENT_SOCKET), "a stale agent socket")?;
    let listener = UnixListener::bind(file(AGENT_SOCKET)).context("binding the agent socket")?;

    // A wrong path fails here, with no guest booted and no disk mounted.
    session::check_output_files(spec)?;
    // The report is this run's verdict, so one from an earlier run must not
    // survive into it. Nor may the mark its VM process left.
    remove_stale(&file(REPORT), "the previous report")?;
    remove_stale(&file(ENTER_MARK), "the previous run's mark")?;
    // libkrun writes the console to the pipe, and the capture keeps the end
    // of it in the log. See `console.rs` for why it is not a plain file.
    let capture = console::capture(&file(CONSOLE_PIPE), &file(CONSOLE_LOG))
        .context("setting up the guest console")?;
    let (stack, net_link) = network(spec)?.unzip();

    let gone = Arc::new(Flag::new().context("creating the flag for the VM's end")?);
    let launched = launch(launcher, setting.spec_path, setting.origin, net_link)?;
    let _lifeline = launched.lifeline;
    let vm = Vm::watch(launched.child, Arc::clone(&gone))?;

    let boot = Boot::new(
        spec.boot_timeout_secs
            .map_or(deadlines.boot, Duration::from_secs),
        Some(gone),
        Some(Arc::clone(&setting.stop)),
    );
    let run = Run {
        spec,
        setting,
        deadlines,
        began,
    };
    // By the time this returns the session is closed, which is the agent's
    // cue to stop the guest if it was not told to already.
    match run.drive(listener, &boot, stack.as_ref()) {
        Ended::Finished {
            mut report,
            all_ok,
            bye,
        } => {
            let status = vm.wait(deadlines.stop);
            if status.is_none() {
                say!(
                    "enclo-shim: the guest did not stop within {}s of poweroff, so the VM \
                     process is killed",
                    deadlines.stop.as_secs_f64()
                );
                vm.kill();
            }
            report["shutdown"] = json!(match (&bye, status) {
                (Some(bye), Some(_)) => shutdown_name(bye),
                _ => "killed",
            });
            publish(&file(REPORT), &report)?;
            match (all_ok, status) {
                (false, _) if setting.stop.is_raised() => {
                    bail!("the run was stopped before its commands had finished")
                }
                (false, _) => bail!("a command failed, see the output above"),
                (true, None) => bail!("the commands succeeded but the VM process had to be killed"),
                (true, Some(status)) if !status.success() => {
                    bail!("the commands succeeded but the VM process ended with {status}")
                }
                (true, Some(_)) if bye.is_none() => {
                    bail!("the commands succeeded but the guest never said it had shut down")
                }
                (true, Some(_)) => Ok(ExitCode::SUCCESS),
            }
        }
        Ended::Broken { error, connected } => {
            // Said before the console is quoted. A reader of this log takes
            // what comes before the quote for the shim's own words.
            say!("enclo-shim: {error:#}");
            // Decided from the error alone. A guest whose agent this shim
            // refused stops at once when the session closes, so whether the
            // VM process has ended by the time anyone looks says nothing
            // about who ended the run.
            let went_away = session::went_away(&error);
            // A guest that got as far as its agent may have the disk
            // mounted, and is now unmounting it because the session
            // closed. One that never dialled in has nothing to finish.
            let patience = if connected || went_away {
                deadlines.stop
            } else {
                Duration::ZERO
            };
            let status = vm.wait(patience);
            if status.is_none() {
                vm.kill();
            }
            capture.settle();
            print_console_tail(&file(CONSOLE_LOG));
            match status {
                // The guest stopped before the run finished. libkrun
                // reports that as a successful exit, so the session that
                // broke first is the only sign of it.
                Some(status) if status.success() && went_away => {
                    say!("enclo-shim: the guest stopped before the run finished");
                    Ok(ExitCode::from(EXIT_GUEST_STOPPED))
                }
                Some(status) if status.success() => {
                    bail!("the run did not finish, and the guest was stopped")
                }
                Some(status) => bail!("the VM process failed with {status}"),
                None => bail!("the run did not finish, and the VM process was killed"),
            }
        }
    }
}

/// How the session of one run ended.
enum Ended {
    /// Every command has its entry and the guest was told to power off.
    Finished {
        /// The report, complete but for how the VM process ended.
        report: serde_json::Value,
        all_ok: bool,
        /// The agent's last word, if it had one.
        bye: Option<Bye>,
    },
    /// The session broke, and there is nothing to report.
    Broken {
        error: anyhow::Error,
        /// Whether the agent ever dialled in.
        connected: bool,
    },
}

/// What the session of one run works with.
struct Run<'a> {
    spec: &'a Spec,
    setting: &'a Setting<'a>,
    deadlines: &'a Deadlines,
    began: Option<SystemTime>,
}

impl Run<'_> {
    /// Takes the guest from its first connection to the power-off.
    ///
    /// Every run ends with a power-off, a run that timed out or was asked
    /// to stop included: the command was ended in the guest, so the agent
    /// is free to unmount.
    fn drive(
        &self,
        listener: UnixListener,
        boot: &Boot,
        stack: Option<&enclo_net::Handle>,
    ) -> Ended {
        let (spec, stop) = (self.spec, &self.setting.stop);
        let link = match Session::accept(&listener, boot) {
            Ok(link) => link,
            Err(error) => {
                return Ended::Broken {
                    error,
                    connected: false,
                };
            }
        };
        let broken = |error| Ended::Broken {
            error,
            connected: true,
        };
        let mut session = match Session::greet(link, spec, boot) {
            Ok(session) => session,
            Err(error) => return broken(error),
        };

        let mut results = Vec::new();
        let mut timed_out = false;
        let mut next = 0;
        while next < spec.exec.len() && !stop.is_raised() {
            let exec = &spec.exec[next];
            next += 1;
            // Stream zero is control, so execs count from one.
            let result = match session.exec(next as u32, exec, spec.output_limit_bytes) {
                Ok(result) => result,
                Err(error) => return broken(error),
            };
            match (result.outcome, result.code) {
                (Outcome::TimedOut, _) => say!(
                    "enclo-shim: {:?} timed out after {}s",
                    result.argv,
                    exec.timeout_secs
                ),
                (Outcome::Signaled, _) => say!(
                    "enclo-shim: {:?} was killed by signal {}",
                    result.argv,
                    result.signal
                ),
                (_, Some(code)) if code != 0 => {
                    say!("enclo-shim: {:?} exited with status {code}", result.argv);
                }
                _ => {}
            }
            timed_out = result.outcome == Outcome::TimedOut;
            let last = timed_out || (spec.stop_on_failure && !result.succeeded());
            results.push(result);
            if last {
                break;
            }
        }
        // Whatever is left was never started. Each still gets its entry, so
        // the report has one per command of the spec, in the spec's order.
        results.extend(spec.exec[next..].iter().map(ExecResult::not_run));
        let all_ok = results.iter().all(ExecResult::succeeded);
        let net = stack.map(|s| s.stats());

        let patience =
            self.deadlines.poweroff + Duration::from_millis(self.setting.grace_ms.into());
        let bye = match session.poweroff(self.setting.grace_ms, patience) {
            Ok(bye) => {
                if !bye.detail.is_empty() {
                    say!(
                        "enclo-shim: the guest reported while shutting down: {}",
                        session::printable(&bye.detail)
                    );
                }
                Some(bye)
            }
            // The guest went away under the power-off, with no word on its
            // disk. That is a guest that stopped by itself, as it is under
            // a command, unless a command timed out: that result is known
            // and is worth more than this failure.
            Err(error) if session::went_away(&error) && !timed_out => return broken(error),
            // A command that would not end, an agent that stopped
            // answering, or one that took only part of a frame, which the
            // session refuses to send anything after. The commands' own
            // results are known, so the report is written all the same,
            // and says that the VM was ended as it was.
            Err(error) => {
                say!("enclo-shim: {error:#}");
                None
            }
        };
        Ended::Finished {
            report: self.report(&session, &results, net, all_ok),
            all_ok,
            bye,
        }
    }

    /// How long after `start` the VM process handed itself to libkrun,
    /// from the mark it left. Zero when there is no telling.
    fn vm_enter(&self) -> Duration {
        let mark = fs::read_to_string(self.setting.dir.join(ENTER_MARK)).ok();
        let entered = mark
            .and_then(|text| text.trim().parse::<u64>().ok())
            .map(|nanos| UNIX_EPOCH + Duration::from_nanos(nanos));
        match (entered, self.began) {
            (Some(entered), Some(began)) => entered.duration_since(began).unwrap_or_default(),
            _ => Duration::ZERO,
        }
    }

    fn report(
        &self,
        session: &Session,
        results: &[ExecResult],
        net: Option<StatsSnapshot>,
        all_ok: bool,
    ) -> serde_json::Value {
        let start = self.setting.start;
        let marks = &session.marks;
        let (hello, ready) = (&session.hello, &session.ready);
        let guest_ms = |from: u64, to: u64| millis(Duration::from_nanos(to.saturating_sub(from)));

        json!({
            "result": if all_ok { "ok" } else { "failed" },
            // The spec this run was started with, as it was named on the
            // command line. A run directory is reused, and this is how a
            // reader tells that a report belongs to the run it is asking
            // about.
            "spec": self.setting.spec_path,
            // "clean" when the agent unmounted the writable disk, "unclean"
            // when it said it could not, and "killed" when it never
            // answered or the VM process had to be ended as it was. The
            // caller fills it in once that process is gone.
            "shutdown": null,
            "boot_ms": {
                // Host clock, from the first line of the supervisor's main.
                "shim_start_to_vm_enter": millis(self.vm_enter()),
                "shim_start_to_agent_connect": millis(marks.agent_connected - start),
                "shim_start_to_hello": millis(marks.hello - start),
                "shim_start_to_ready": millis(marks.ready - start),
                // Guest clock, from the moment the guest kernel started.
                "guest_kernel_to_agent_main": guest_ms(0, hello.agent_start_boot_ns),
                "guest_agent_main_to_hello": guest_ms(hello.agent_start_boot_ns, hello.hello_boot_ns),
                "guest_mount_root": guest_ms(ready.configure_boot_ns, ready.root_mounted_boot_ns),
                "guest_network": guest_ms(ready.root_mounted_boot_ns, ready.network_up_boot_ns),
            },
            "guest": {
                "kernel_release": ready.kernel_release,
                "agent_pid": ready.pid,
                "agent_version": hello.agent_version,
                "filesystems": ready.filesystems,
            },
            "exec": results.iter().map(|r| json!({
                "argv": r.argv,
                // One of exited, signaled, timed_out and not_run. `code` is
                // null for the last two, which have no exit code.
                "status": r.outcome.name(),
                "code": r.code,
                "signal": r.signal,
                "guest_ms": millis(r.guest_duration),
                "host_ms": millis(r.host_duration),
                "stdout_bytes": r.stdout_bytes,
                "stderr_bytes": r.stderr_bytes,
                "stdout_truncated": r.stdout_truncated,
                "stderr_truncated": r.stderr_truncated,
            })).collect::<Vec<_>>(),
            "net": net.map(|n| json!({
                "frames_from_guest": n.frames_from_guest,
                "frames_to_guest": n.frames_to_guest,
                "bytes_from_guest": n.bytes_from_guest,
                "bytes_to_guest": n.bytes_to_guest,
                "tcp_accepted": n.tcp_accepted,
                "tcp_denied": n.tcp_denied,
                "tcp_dial_failed": n.tcp_dial_failed,
                "tcp_bytes_up": n.tcp_bytes_up,
                "tcp_bytes_down": n.tcp_bytes_down,
                "dns_queries": n.dns_queries,
                "dns_answers": n.dns_answers,
                "dns_dropped": n.dns_dropped,
            })),
        })
    }
}

/// The word the report has for how the guest's disk was left.
fn shutdown_name(bye: &Bye) -> &'static str {
    if bye.clean { "clean" } else { "unclean" }
}

/// Writes the report whole or not at all, since whoever started the run
/// reads it as the verdict: a temporary file first, then a rename over the
/// real name.
fn publish(path: &Path, report: &serde_json::Value) -> Result<()> {
    let mut partial = path.as_os_str().to_owned();
    partial.push(".tmp");
    let partial = PathBuf::from(partial);
    fs::write(&partial, format!("{report:#}\n")).context("writing the report")?;
    fs::rename(&partial, path).context("publishing the report")?;
    summarize(report);
    io::stdout().flush().ok();
    Ok(())
}

fn millis(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 1e5).round() / 100.0
}

fn summarize(report: &serde_json::Value) {
    let boot = &report["boot_ms"];
    say!(
        "enclo-shim: {} ms to hello, {} ms to ready, guest kernel to agent {} ms, result {}",
        boot["shim_start_to_hello"],
        boot["shim_start_to_ready"],
        boot["guest_kernel_to_agent_main"],
        report["result"].as_str().unwrap_or("?"),
    );
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::os::fd::RawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::thread::JoinHandleExt;
    use std::sync::MutexGuard as Guard;

    use enclo_proto::{
        Body, ExecExit, ExecOutput, Frame, Hello, PROTOCOL_VERSION, Ready, capability, read_frame,
        write_frame,
    };

    use super::*;

    /// Short enough that a test that waits for each of them in turn is
    /// over in about a second.
    fn deadlines() -> Deadlines {
        Deadlines {
            boot: Duration::from_secs(5),
            poweroff: Duration::from_millis(300),
            stop: Duration::from_millis(300),
            orphan: Duration::from_millis(300),
        }
    }

    const TEST_GRACE_MS: u32 = 100;

    /// The tests that start a stand-in VM process take turns. One of them
    /// counts the descriptors its child has, and a descriptor another test
    /// creates at the moment of a fork could be counted with them.
    fn one_at_a_time() -> Guard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        TURN.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A run directory with a spec and three empty images. Under /tmp, as
    /// the socket's path must fit in a socket address.
    fn run_dir(name: &str, network: bool) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/enclo-sv-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for image in ["system", "root", "disk"] {
            fs::write(dir.join(image), b"").unwrap();
        }
        let network = if network {
            r#""network": { "address": "10.60.0.2", "prefix_len": 24, "gateway": "10.60.0.1",
                            "dns_upstream": ["127.0.0.1"] },"#
        } else {
            ""
        };
        let text = format!(
            r#"{{ "system_image": "system", "root_image": "root", "writable_disk": "disk",
                  "run_dir": "{dir}", {network}
                  "exec": [{{ "argv": ["echo", "hi"], "stdout_file": "{dir}/out" }}] }}"#,
            dir = dir.display()
        );
        fs::write(dir.join("spec.json"), text).unwrap();
        dir
    }

    /// Runs the supervisor on the spec in `dir`, with `script` for the VM
    /// process. The script runs in `sh -c`, with the run directory as `$1`.
    fn supervise_with(dir: &Path, script: &'static str) -> Result<ExitCode> {
        let spec_path = dir.join("spec.json");
        let spec = Spec::load(&spec_path).unwrap();
        let shown = dir.to_owned();
        let launcher = VmLauncher::new(move |_| {
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(script).arg("sh").arg(&shown);
            command
        });
        let setting = Setting {
            start: Instant::now(),
            spec_path: &spec_path,
            dir,
            origin: None,
            grace_ms: TEST_GRACE_MS,
            stop: Arc::new(Flag::new().unwrap()),
        };
        supervise(&spec, &setting, &launcher, &deadlines())
    }

    /// A stand-in VM process that writes its pid and then waits until the
    /// file `stop` appears, which is how a test makes it end with status 0,
    /// the way libkrun ends the real one.
    const UNTIL_STOPPED: &str = r#"echo $$ > "$1/vm.pid"
        while [ ! -e "$1/stop" ]; do sleep 0.01; done"#;

    /// Every agent of these tests offers what the shim needs.
    fn hello() -> Frame {
        let capabilities = [
            capability::EXEC,
            capability::EXEC_MULTI,
            capability::EXEC_SIGNAL,
            capability::POWEROFF_GRACE,
        ];
        Frame::control(Body::Hello(Hello {
            protocol: PROTOCOL_VERSION,
            capabilities: capabilities.iter().map(|&c| c.to_owned()).collect(),
            agent_version: "test".to_owned(),
            agent_start_boot_ns: 0,
            hello_boot_ns: 0,
        }))
    }

    /// What a scripted agent does with one frame from the shim.
    enum Answer {
        Send(Vec<Frame>),
        /// Closes the connection, as the agent's end does when libkrun ends
        /// the VM process.
        HangUp,
    }

    /// A stand-in agent that dials the run directory's socket, says hello,
    /// and answers each frame with `answer`. It returns what it was sent.
    fn agent(
        dir: &Path,
        mut answer: impl FnMut(&Frame) -> Answer + Send + 'static,
    ) -> thread::JoinHandle<Vec<Frame>> {
        let socket = dir.join(AGENT_SOCKET);
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match UnixStream::connect(&socket) {
                    Ok(stream) => break stream,
                    Err(_) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("the shim never listened on {}: {e}", socket.display()),
                }
            };
            write_frame(&mut stream, &hello()).unwrap();
            let mut sent = Vec::new();
            while let Ok(Some(frame)) = read_frame(&mut stream) {
                let answer = answer(&frame);
                sent.push(frame);
                match answer {
                    Answer::Send(frames) => {
                        for frame in frames {
                            if write_frame(&mut stream, &frame).is_err() {
                                return sent;
                            }
                        }
                    }
                    Answer::HangUp => return sent,
                }
            }
            sent
        })
    }

    /// Ready, a command that prints and exits 0, and a bye that says the
    /// disk was unmounted, after which the VM process ends.
    fn well_behaved(dir: &Path) -> impl FnMut(&Frame) -> Answer + Send + 'static {
        let stop = dir.join("stop");
        move |frame| match &frame.body {
            Some(Body::Configure(_)) => Answer::Send(vec![Frame::control(Body::Ready(Ready {
                kernel_release: "6.12-test".to_owned(),
                ..Default::default()
            }))]),
            Some(Body::ExecStart(_)) => Answer::Send(vec![
                Frame::on(
                    frame.stream,
                    Body::ExecOutput(ExecOutput {
                        fd: 1,
                        data: b"hi\n".to_vec(),
                    }),
                ),
                Frame::on(frame.stream, Body::ExecExit(ExecExit::default())),
            ]),
            Some(Body::Poweroff(_)) => {
                let bye = Frame::control(Body::Bye(Bye {
                    clean: true,
                    detail: String::new(),
                }));
                // The guest stops once it has said bye.
                let stop = stop.clone();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(20));
                    fs::write(stop, b"").unwrap();
                });
                Answer::Send(vec![bye])
            }
            _ => Answer::Send(Vec::new()),
        }
    }

    fn report_of(dir: &Path) -> serde_json::Value {
        let text = fs::read_to_string(dir.join(REPORT)).expect("no report was written");
        serde_json::from_str(&text).unwrap()
    }

    /// Whether a process with this id still exists, collected or not.
    fn exists(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 checks only, and takes no pointers.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn pid_in(dir: &Path) -> libc::pid_t {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = fs::read_to_string(dir.join("vm.pid"))
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "the stand-in never wrote its pid"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_normal_run_reports_a_clean_shutdown_and_the_network() {
        let _turn = one_at_a_time();
        let dir = run_dir("normal", true);
        let agent = agent(&dir, well_behaved(&dir));
        let code = supervise_with(&dir, UNTIL_STOPPED).expect("the run failed");
        assert_eq!(code, ExitCode::SUCCESS);

        let report = report_of(&dir);
        assert_eq!(report["result"], "ok");
        assert_eq!(report["shutdown"], "clean");
        assert_eq!(report["spec"], dir.join("spec.json").display().to_string());
        assert_eq!(report["guest"]["kernel_release"], "6.12-test");
        assert_eq!(report["exec"][0]["status"], "exited");
        assert_eq!(report["exec"][0]["code"], 0);
        assert_eq!(report["exec"][0]["stdout_bytes"], 3);
        assert!(
            report["net"]["frames_from_guest"].is_u64(),
            "no net block: {report:#}"
        );
        assert_eq!(fs::read(dir.join("out")).unwrap(), b"hi\n");

        let sent = agent.join().unwrap();
        let kinds: Vec<&str> = sent.iter().map(session::kind).collect();
        assert_eq!(kinds, ["configure", "exec start", "poweroff"]);
        let Some(Body::Poweroff(poweroff)) = &sent[2].body else {
            unreachable!()
        };
        assert_eq!(poweroff.grace_ms, TEST_GRACE_MS);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_run_without_a_network_reports_none() {
        let _turn = one_at_a_time();
        let dir = run_dir("nonet", false);
        let agent = agent(&dir, well_behaved(&dir));
        assert_eq!(
            supervise_with(&dir, UNTIL_STOPPED).unwrap(),
            ExitCode::SUCCESS
        );
        assert!(report_of(&dir)["net"].is_null());
        agent.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_vm_process_that_fails_before_hello_fails_the_run_at_once() {
        let _turn = one_at_a_time();
        let dir = run_dir("early", false);
        let started = Instant::now();
        let err = supervise_with(&dir, "exit 1").unwrap_err();
        let took = started.elapsed();
        // The boot deadline is five seconds. The run must not wait for it.
        assert!(took < Duration::from_secs(1), "took {took:?}");
        assert!(
            format!("{err:#}").contains("the VM process failed"),
            "{err:#}"
        );
        assert!(!dir.join(REPORT).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_guest_that_stops_before_hello_is_the_guests_doing() {
        let _turn = one_at_a_time();
        let dir = run_dir("earlyzero", false);
        let started = Instant::now();
        let code = supervise_with(&dir, "exit 0").unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(code, ExitCode::from(EXIT_GUEST_STOPPED));
        assert!(!dir.join(REPORT).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_guest_that_stops_in_the_middle_of_a_command_gives_exit_3_and_no_report() {
        let _turn = one_at_a_time();
        let dir = run_dir("midway", false);
        let mut ready = well_behaved(&dir);
        let stop = dir.join("stop");
        // The guest restarts itself while the command runs: libkrun ends
        // the VM process with status 0, and the agent's socket closes.
        let agent = agent(&dir, move |frame| match &frame.body {
            Some(Body::ExecStart(_)) => {
                fs::write(&stop, b"").unwrap();
                thread::sleep(Duration::from_millis(50));
                Answer::HangUp
            }
            _ => ready(frame),
        });
        let code = supervise_with(&dir, UNTIL_STOPPED).unwrap();
        assert_eq!(code, ExitCode::from(EXIT_GUEST_STOPPED));
        assert!(!dir.join(REPORT).exists());
        agent.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_agent_that_never_says_bye_gets_its_vm_killed() {
        let _turn = one_at_a_time();
        let dir = run_dir("nobye", false);
        let mut ready = well_behaved(&dir);
        let (powered_off, poweroff_at) = std::sync::mpsc::channel();
        let agent = agent(&dir, move |frame| match &frame.body {
            Some(Body::Poweroff(_)) => {
                powered_off.send(Instant::now()).unwrap();
                Answer::Send(Vec::new())
            }
            _ => ready(frame),
        });
        // A VM process that never ends by itself.
        let err = supervise_with(&dir, r#"echo $$ > "$1/vm.pid"; exec sleep 1000"#).unwrap_err();
        let ended = Instant::now();
        assert!(format!("{err:#}").contains("had to be killed"), "{err:#}");

        let waited = ended - poweroff_at.recv().unwrap();
        let d = deadlines();
        let patience = d.poweroff + Duration::from_millis(TEST_GRACE_MS.into()) + d.stop;
        assert!(waited >= patience, "gave up after {waited:?}");
        assert!(
            waited < patience + Duration::from_secs(2),
            "took {waited:?}"
        );

        let report = report_of(&dir);
        assert_eq!(report["shutdown"], "killed");
        // The command's own result is known, and kept.
        assert_eq!(report["exec"][0]["status"], "exited");
        assert!(!exists(pid_in(&dir)), "the VM process is still there");
        agent.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The descriptors this process would hand to any child: the ones open
    /// without close-on-exec, which it may have been given itself.
    fn inheritable() -> BTreeSet<RawFd> {
        (3..1024)
            .filter(|&fd| {
                // SAFETY: F_GETFD reads a flag and takes no pointers.
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                flags >= 0 && flags & libc::FD_CLOEXEC == 0
            })
            .collect()
    }

    #[test]
    fn the_vm_process_gets_exactly_the_lifeline_and_the_network_link() {
        let _turn = one_at_a_time();
        let dir = run_dir("fds", true);
        let ambient = inheritable();
        let agent = agent(&dir, well_behaved(&dir));
        // `test -e /dev/fd/N` asks about the shell's own descriptors and
        // opens none, so it lists exactly what the shell was started with.
        let script = r#"fd=3
            while [ $fd -lt 1024 ]; do
                [ -e /dev/fd/$fd ] && echo $fd >> "$1/fds"
                fd=$((fd + 1))
            done
            echo "$ENCLO_VM_LIFELINE_FD $ENCLO_VM_NET_FD" > "$1/named"
            while [ ! -e "$1/stop" ]; do sleep 0.01; done"#;
        assert_eq!(supervise_with(&dir, script).unwrap(), ExitCode::SUCCESS);
        agent.join().unwrap();

        let named: Vec<RawFd> = fs::read_to_string(dir.join("named"))
            .unwrap()
            .split_whitespace()
            .map(|n| n.parse().unwrap())
            .collect();
        assert_eq!(named.len(), 2, "both descriptors are named");
        let open: BTreeSet<RawFd> = fs::read_to_string(dir.join("fds"))
            .unwrap()
            .lines()
            .map(|n| n.parse().unwrap())
            .collect();
        let extra: BTreeSet<RawFd> = open.difference(&ambient).copied().collect();
        assert_eq!(extra, named.into_iter().collect::<BTreeSet<_>>());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_vm_process_starts_with_no_signal_blocked() {
        let _turn = one_at_a_time();
        let dir = run_dir("mask", false);
        // The agent says bye and leaves the VM process running. Only the
        // SIGTERM below can end it before the supervisor kills it.
        let mut ready = well_behaved(&dir);
        let agent = agent(&dir, move |frame| match &frame.body {
            Some(Body::Poweroff(_)) => Answer::Send(vec![Frame::control(Body::Bye(Bye {
                clean: true,
                detail: String::new(),
            }))]),
            _ => ready(frame),
        });
        let script = r#"trap 'exit 0' TERM
            echo $$ > "$1/vm.pid"
            while :; do sleep 0.01; done"#;
        // Blocked in the thread that starts the child, as `one_shot` blocks
        // them before anything else. A child that kept the mask would never
        // see the SIGTERM, and would be killed after the stop deadline.
        let run = thread::spawn({
            let dir = dir.clone();
            move || {
                let blocked = block_stop_signals().unwrap();
                let code = supervise_with(&dir, script);
                // SAFETY: the set came from `block_stop_signals`, and the
                // call keeps no pointer to it.
                unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &blocked, std::ptr::null_mut()) };
                code
            }
        });
        let pid = pid_in(&dir);
        // SAFETY: kill takes no pointers.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let code = run.join().unwrap();
        // Before the power-off the VM process ending is a guest that
        // stopped by itself, and after it a clean run. Either way it ended
        // of the signal, and was not killed.
        let code = code.expect("the VM process ignored SIGTERM and had to be killed");
        assert!(
            code == ExitCode::SUCCESS || code == ExitCode::from(EXIT_GUEST_STOPPED),
            "{code:?}"
        );
        agent.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Set in the child that [`passes_with_stderr_unread`] starts.
    const STDERR_UNREAD: &str = "ENCLO_SV_STDERR_UNREAD";

    /// Runs the test `name` again in a child process whose stderr is a pipe
    /// with no reader, as it is for a supervisor whose terminal hung up or
    /// whose log reader died, and says whether it passed there. The child
    /// aborts on a panic, as the supervisor does, so a failed write to
    /// stderr that panics shows up as SIGABRT.
    ///
    /// `dir_name` is the name the child gives [`run_dir`], if it makes one.
    fn passes_with_stderr_unread(name: &str, dir_name: &str) -> bool {
        let (unread, stderr) = session::pipe().unwrap();
        // Gone before the child starts, so its first write already fails.
        drop(unread);
        // A file and not a pipe: a child that dies leaves its stand-in VM
        // process behind, and that one would hold a pipe open for ever.
        let log = PathBuf::from(format!(
            "/tmp/enclo-sv-{}-{dir_name}.log",
            std::process::id()
        ));
        // `--nocapture`, because a captured test writes its messages to a
        // buffer, which never fails, and not to the descriptor.
        let mut child = Command::new(env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env(STDERR_UNREAD, "1")
            .stdin(std::process::Stdio::null())
            .stdout(fs::File::create(&log).unwrap())
            .stderr(stderr)
            .spawn()
            .unwrap();
        let status = child.wait().unwrap();

        // A child that passed has cleaned up. One that died has left a
        // stand-in that waits for a stop file its agent will never write.
        let left = PathBuf::from(format!("/tmp/enclo-sv-{}-{dir_name}", child.id()));
        if let Some(pid) = fs::read_to_string(left.join("vm.pid"))
            .ok()
            .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
        {
            // SAFETY: kill takes no pointers. The stand-in never ends by
            // itself, so the number is still its own.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = fs::remove_dir_all(&left);
        let stdout = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);

        assert_eq!(
            status.signal(),
            None,
            "the child died of a signal, after this on its stdout: {stdout}"
        );
        assert!(
            stdout.contains("1 passed") || !status.success(),
            "the child ran no test: {stdout}"
        );
        status.success()
    }

    #[test]
    fn a_run_whose_stderr_has_no_reader_still_runs_every_command_and_reports() {
        if env::var_os(STDERR_UNREAD).is_none() {
            let _turn = one_at_a_time();
            assert!(passes_with_stderr_unread(
                "supervisor::tests::a_run_whose_stderr_has_no_reader_still_runs_every_command_and_reports",
                "unread",
            ));
            return;
        }
        abort_on_panic();
        let dir = run_dir("unread", false);
        // Two commands. The first names no file for its stderr, so what it
        // prints there goes to the shim's own, and then it fails, which the
        // supervisor says there too. Both writes fail.
        let spec = fs::read_to_string(dir.join("spec.json"))
            .unwrap()
            .replace(r#""exec": ["#, r#""exec": [{ "argv": ["false"] },"#);
        fs::write(dir.join("spec.json"), spec).unwrap();
        let mut ready = well_behaved(&dir);
        let agent = agent(&dir, move |frame| match &frame.body {
            Some(Body::ExecStart(_)) if frame.stream == 1 => Answer::Send(vec![
                Frame::on(
                    frame.stream,
                    Body::ExecOutput(ExecOutput {
                        fd: 2,
                        data: b"oops\n".to_vec(),
                    }),
                ),
                Frame::on(
                    frame.stream,
                    Body::ExecExit(ExecExit {
                        code: 4,
                        ..Default::default()
                    }),
                ),
            ]),
            _ => ready(frame),
        });
        let err = supervise_with(&dir, UNTIL_STOPPED).unwrap_err();
        assert!(format!("{err:#}").contains("a command failed"), "{err:#}");
        let report = report_of(&dir);
        assert_eq!(report["shutdown"], "clean");
        assert_eq!(report["exec"][0]["code"], 4);
        assert_eq!(report["exec"][0]["stderr_truncated"], true);
        assert_eq!(report["exec"][1]["status"], "exited");
        assert_eq!(fs::read(dir.join("out")).unwrap(), b"hi\n");
        agent.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stop_signal_is_taken_when_stderr_has_no_reader() {
        if env::var_os(STDERR_UNREAD).is_none() {
            let _turn = one_at_a_time();
            assert!(passes_with_stderr_unread(
                "supervisor::tests::a_stop_signal_is_taken_when_stderr_has_no_reader",
                "signal",
            ));
            return;
        }
        // SIGHUP, which is what a terminal that closed sends, and after
        // which every write to that terminal fails.
        let blocked = block_stop_signals().unwrap();
        abort_on_panic();
        let stop = Arc::new(Flag::new().unwrap());
        let signals = wait_for_stop_signals(blocked, Arc::clone(&stop)).unwrap();
        // To that thread alone. The test harness's own threads do not block
        // the signal, and one sent to the process could land on them.
        // SAFETY: the thread never returns, so the handle still names it. A
        // signal that comes before it reaches sigwait waits for it, since
        // the thread was started with the signal blocked.
        let sent = unsafe { libc::pthread_kill(signals.as_pthread_t() as _, libc::SIGHUP) };
        assert_eq!(sent, 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !stop.is_raised() {
            assert!(Instant::now() < deadline, "the stop flag was never raised");
            thread::sleep(Duration::from_millis(5));
        }
    }
}
