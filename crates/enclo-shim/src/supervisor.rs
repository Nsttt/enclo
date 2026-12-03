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
//! The supervisor runs in one of two modes, on one engine: the
//! multiplexer of `mux.rs` over the agent link, and the command ladder of
//! `jobs.rs`.
//!
//! - `run` boots, runs the spec's commands one after the other, powers off
//!   and writes `report.json`. See [`one_shot`].
//! - `serve` boots and stays up. It takes commands over `ctl.sock`, runs
//!   them side by side, and shuts down when it is told to, when it has been
//!   idle for its timeout, or when something outside ends the VM. See
//!   [`serve`].

// On Windows the lifeline and the stop signals are `()`, standing in for
// what Unix has: see the type aliases below.
#![cfg_attr(windows, allow(clippy::let_unit_value, clippy::unit_arg))]

use std::env;
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::net::SocketAddrV4;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus};
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use enclo_ctl::signal;
use enclo_ctl::{LastShutdown, NetCounters, Reason, ShutdownReply, VmPhase, VmState, files};
use enclo_net::{StackConfig, StatsSnapshot};
use enclo_proto::{Bye, ExecStart};
use enclo_sys::UnixListener;
use enclo_sys::fs::RawFile;
use serde_json::json;

use crate::console;
use crate::ctl;
use crate::jobs::{
    self, Ask, Config, End, Facts, Jobs, Ladder, Ran, Why, finalise_lost, next_exec_number,
    run_command,
};
use crate::mux::{Mux, Out};
use crate::session::{self, Boot, ExecResult, Flag, Outcome, Session, Sink, Target};
use crate::spec::{ServeSpec, Spec};
use crate::state;
use crate::timers::{self, Timer};
#[cfg(unix)]
use crate::vm::{LIFELINE_ENV, NET_ENV};
use crate::{
    AGENT_SOCKET, CONSOLE_LOG, CONSOLE_PIPE, ENTER_MARK, EXIT_GUEST_STOPPED, REPORT,
    print_console_tail,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::{Vm, adopt_lock, block_stop_signals, launch, on_stop_signals};

/// What the VM process holds that keeps it from being orphaned: on Unix
/// the lifeline's write end, and on Windows nothing, since the VM process
/// waits on this process itself.
#[cfg(unix)]
type Lifeline = OwnedFd;
#[cfg(windows)]
type Lifeline = ();
/// The VM's end of the network link: on Unix one end of a socket pair, and
/// on Windows nothing, since the VMM dials the stack's socket by its path.
#[cfg(unix)]
type VmNet = OwnedFd;
#[cfg(windows)]
type VmNet = ();
/// The stop signals, blocked: on Unix a signal set, and on Windows nothing,
/// where the console's Ctrl events stand in for them.
#[cfg(unix)]
type StopSignals = libc::sigset_t;
#[cfg(windows)]
type StopSignals = ();
/// The sandbox's lock, held open.
#[cfg(unix)]
type Lock = OwnedFd;
#[cfg(windows)]
type Lock = fs::File;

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
    /// Between SIGTERM and SIGKILL for a command of `run` whose time is up
    /// or whose run was asked to stop. A serving supervisor takes its own
    /// from the spec.
    pub kill_grace: Duration,
    /// For a command that was sent SIGKILL to be reported gone, before a
    /// serving supervisor gives up on it.
    pub give_up: Duration,
    /// For the VM process to end when no bye came.
    pub stop_without_bye: Duration,
    /// For the power-off of an agent that once failed to take a frame in
    /// time, on top of the grace.
    pub poweroff_unhealthy: Duration,
    /// Between two looks of the timer of a serving supervisor.
    pub tick: Duration,
}

impl Default for Deadlines {
    fn default() -> Deadlines {
        Deadlines {
            boot: Duration::from_secs(30),
            poweroff: Duration::from_secs(20),
            stop: Duration::from_secs(10),
            orphan: Duration::from_secs(30),
            kill_grace: Duration::from_secs(5),
            give_up: Duration::from_secs(10),
            stop_without_bye: Duration::from_secs(2),
            poweroff_unhealthy: Duration::from_secs(5),
            tick: timers::TICK,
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
    lifeline: Lifeline,
}

/// Starts the VM process with the two descriptors it is meant to have: the
/// read end of a new lifeline and, with a network, its end of the link.
///
/// Every descriptor this process opens is closed by an exec. The two are
/// let through in the child, between the fork and the exec, so that no
/// other child of this process could ever get them.
///
/// `lock` is the sandbox's lock, passed the same way: the VM process holds
/// it too, so the lock stays held until the last of the two is gone, and a
/// second VM can never boot on the same disk while this one still runs.
#[cfg(unix)]
fn launch(
    launcher: &VmLauncher,
    spec_path: &Path,
    origin: Option<&Path>,
    net: Option<OwnedFd>,
    lock: Option<RawFd>,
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
        lock,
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
#[cfg(unix)]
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

#[cfg(unix)]
impl Vm {
    /// Starts the thread that waits for the child. When the child ends it
    /// records the status, raises `gone` and runs `ended`.
    fn watch(child: Child, gone: Arc<Flag>, ended: impl FnOnce() + Send + 'static) -> Result<Vm> {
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
            .spawn(move || {
                collect(pid, &exit, &gone);
                ended();
            });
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
#[cfg(unix)]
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
#[cfg(unix)]
fn block_stop_signals() -> io::Result<StopSignals> {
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
fn wait_for_stop_signals(set: StopSignals, stop: Arc<Flag>) -> io::Result<thread::JoinHandle<()>> {
    on_stop_signals(set, move |name| {
        if stop.is_raised() {
            // Already on the way down, and no faster for asking.
            return;
        }
        say!("enclo-shim: got {name}, so the run ends here and the guest powers off");
        stop.raise();
    })
}

/// Starts the `signals` thread, which waits for one of `set` and calls
/// `taken` with its name each time one comes.
#[cfg(unix)]
fn on_stop_signals(
    set: libc::sigset_t,
    taken: impl Fn(&'static str) + Send + 'static,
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
                taken(match signal {
                    libc::SIGTERM => "SIGTERM",
                    libc::SIGINT => "SIGINT",
                    libc::SIGHUP => "SIGHUP",
                    _ => "a signal",
                });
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
///
/// On Windows the VMM takes no socket, so the stack listens on a socket in
/// the run directory and the VMM dials it by its name.
fn network(spec: &Spec) -> Result<Option<(enclo_net::Handle, VmNet)>> {
    let Some(net) = &spec.network else {
        return Ok(None);
    };
    let config = StackConfig {
        gateway: net.gateway,
        prefix_len: net.prefix_len,
        gateway_mac: GATEWAY_MAC,
        dns_upstream: net
            .dns_upstream
            .iter()
            .map(|&ip| SocketAddrV4::new(ip, DNS_PORT))
            .collect(),
        dns_fallback: net.dns_fallback,
        // `none` never gets here: a spec with it has no network.
        egress: net.policy.egress().unwrap_or_default(),
        floor: net.floor()?,
    };
    #[cfg(unix)]
    {
        let (vmm_end, stack_end) = enclo_net::vm_socket_pair().context("creating the net link")?;
        let stack = enclo_net::spawn(config, stack_end).context("starting the network stack")?;
        Ok(Some((stack, vmm_end.into())))
    }
    #[cfg(windows)]
    {
        remove_stale(Path::new(crate::vm::NET_SOCKET), "a stale network socket")?;
        let listener =
            UnixListener::bind(crate::vm::NET_SOCKET).context("binding the network socket")?;
        // The VMM dials it as the VM is built, well within a boot.
        let stack = enclo_net::spawn_listening(config, listener, Duration::from_secs(60))
            .context("starting the network stack")?;
        Ok(Some((stack, ())))
    }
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
    let launched = launch(launcher, setting.spec_path, setting.origin, net_link, None)?;
    let _lifeline = launched.lifeline;
    let vm = Vm::watch(launched.child, Arc::clone(&gone), || {})?;

    let boot = Boot::new(
        spec.boot_timeout_secs
            .map_or(deadlines.boot, Duration::from_secs),
        Some(gone),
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
        let session = match Session::greet(link, spec, boot) {
            Ok(session) => session,
            Err(error) => return broken(error),
        };

        let mux = match Mux::start(session, || {}) {
            Ok(mux) => mux,
            Err(error) => return broken(error),
        };
        // On every way out of here, the agent's cue to stop the guest if it
        // was not told to already.
        let _closing = Closing(&mux);
        let ladder = Ladder {
            kill_grace: self.deadlines.kill_grace,
            // The wait after SIGKILL is the grace once more, as it always
            // was for `run`.
            give_up: self.deadlines.kill_grace,
        };

        let mut results = Vec::new();
        let mut timed_out = false;
        let mut next = 0;
        while next < spec.exec.len() && !stop.is_raised() {
            let exec = &spec.exec[next];
            next += 1;
            let limit = spec.output_limit_bytes;
            let stdout = Sink::open(exec.stdout_file.as_deref(), Target::Stdout, limit);
            let stderr = Sink::open(exec.stderr_file.as_deref(), Target::Stderr, limit);
            let (stream, route) = mux.open(Out::Sink(stdout), stderr, None);
            let start = ExecStart {
                argv: exec.argv.clone(),
                env: exec.env.clone(),
                cwd: exec.cwd.clone(),
                ..ExecStart::default()
            };
            let mut asked = false;
            let ran = run_command(
                &mux,
                stream,
                &route,
                start,
                Duration::from_secs(exec.timeout_secs),
                &ladder,
                &mut || {
                    // A run asked to stop ends the command in progress the
                    // way a timeout does, and its result is what the
                    // signal made of it.
                    if !asked && stop.is_raised() {
                        asked = true;
                        return Some(Ask {
                            signal: signal::TERM,
                            grace: ladder.kill_grace,
                        });
                    }
                    None
                },
            );
            let ran = match ran {
                Ok(ran) if ran.link_ended => return broken(mux.end_error()),
                Ok(ran) => ran,
                Err(error) => return broken(anyhow::Error::new(error).context("sending exec")),
            };
            let result = exec_result(&exec.argv, &ran);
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
        let bye = match mux.poweroff(self.setting.grace_ms, patience) {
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
            report: self.report(&mux, &results, net, all_ok),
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
        session: &Mux,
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
                "dns_refused": n.dns_refused,
                "dns_system": n.dns_system,
            })),
        })
    }
}

/// Closes the agent's connection when it goes out of scope.
struct Closing<'a>(&'a Mux);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// What the report says of one command of `run`.
fn exec_result(argv: &[String], ran: &Ran) -> ExecResult {
    let (outcome, code, signal) = match (&ran.exit, ran.why) {
        (_, Some(Why::Timeout)) => (Outcome::TimedOut, None, 0),
        (Some(exit), _) if exit.signal != 0 => (Outcome::Signaled, Some(exit.code), exit.signal),
        (Some(exit), _) => (Outcome::Exited, Some(exit.code), 0),
        // Asked to stop, and it outlived both signals: what the power-off
        // makes of it next is SIGKILL.
        (None, _) => (Outcome::Signaled, Some(128 + signal::KILL), signal::KILL),
    };
    ExecResult {
        argv: session::shown_argv(argv),
        outcome,
        code,
        signal,
        // The guest's own figure, which a command that timed out never got.
        guest_duration: match (outcome, &ran.exit) {
            (Outcome::TimedOut, _) | (_, None) => Duration::ZERO,
            (_, Some(exit)) => Duration::from_nanos(exit.duration_ns),
        },
        host_duration: ran.host,
        stdout_bytes: ran.stdout_seen,
        stderr_bytes: ran.stderr_seen,
        stdout_truncated: ran.stdout_truncated,
        stderr_truncated: ran.stderr_truncated,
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

/// How long the connections waiting for the shutdown's reply get to write
/// it before the process ends.
const REPLY_PATIENCE: Duration = Duration::from_secs(1);

/// What a test learns of a serving supervisor once it is up.
#[cfg(test)]
#[cfg_attr(windows, allow(dead_code))]
pub struct Observer {
    pub jobs: Arc<Jobs>,
    /// The `signals` thread, as the number `std` gives it: a pthread_t is a
    /// pointer on some hosts, and a pointer cannot cross to another thread.
    pub signals: Option<u64>,
}

/// Where a serving supervisor runs, apart from what its spec says.
struct ServeSetting<'a> {
    start: Instant,
    spec_path: &'a Path,
    /// As in [`Setting`]: empty once the process has moved into it.
    dir: &'a Path,
    origin: Option<&'a Path>,
    /// The sandbox's lock, held for as long as this process lives.
    lock: RawFile,
    /// The stop signals, blocked, for the `signals` thread to wait for.
    signals: Option<StopSignals>,
    /// `shim.log`, when this process's stderr is that file.
    log: Option<PathBuf>,
    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    observer: Option<Sender<Observer>>,
}

/// Takes the sandbox's lock: the descriptor the starter passed, once it is
/// shown to be that file and locked, or the file itself.
///
/// The lock is what says a VM runs on this disk. A supervisor that could
/// not show it holds it must not boot.
#[cfg(unix)]
fn adopt_lock(fd: Option<RawFd>, path: &Path) -> Result<Lock> {
    let lock = match fd {
        Some(fd) => {
            // SAFETY: `stat` is a plain C struct that fstat fills in, and
            // all-zero bytes are a valid value of it.
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: fstat writes to the struct and keeps no pointer.
            if fd < 3 || unsafe { libc::fstat(fd, &mut stat) } != 0 {
                bail!("--lock-fd {fd} is not an open descriptor this process was given");
            }
            let named = fs::metadata(path)
                .with_context(|| format!("looking at the lock file {}", path.display()))?;
            if (stat.st_dev as u64, stat.st_ino as u64) != (named.dev(), named.ino()) {
                bail!("--lock-fd {fd} is not the lock file {}", path.display());
            }
            // SAFETY: the descriptor is open and is the lock file, and the
            // starter handed it to this process to keep.
            unsafe { OwnedFd::from_raw_fd(fd) }
        }
        None => OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("opening the lock file {}", path.display()))?
            .into(),
    };
    // Taking a lock this open file holds already succeeds, so this also
    // checks what the starter passed.
    // SAFETY: flock takes no pointers.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            bail!("the sandbox is in use: another process holds its lock");
        }
        return Err(err).context("locking the sandbox");
    }
    // Close-on-exec from here on, and passed to the VM process on purpose.
    // SAFETY: fcntl on a descriptor this function owns, with no pointers.
    if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error()).context("setting up the lock");
    }
    Ok(lock)
}

/// The free space on the volume that holds `path`, for a process that is
/// not root.
fn free_space(path: &Path) -> io::Result<u64> {
    enclo_sys::fs::free_space(path)
}

/// The `serve` subcommand: boots the VM and keeps it up, taking commands
/// over the control socket, until something ends it. See section 7 of the
/// design for what does.
///
/// It exits with 0 once the shutdown is done, whatever its reason, and
/// with 1 when the VM did not boot.
pub fn serve(
    start: Instant,
    spec_path: &Path,
    lock_fd: Option<RawFile>,
    launcher: &VmLauncher,
    deadlines: &Deadlines,
) -> Result<ExitCode> {
    let signals = block_stop_signals().context("blocking the stop signals")?;
    abort_on_panic();
    // Everything this process creates is its owner's alone: the sockets,
    // the records, the output of commands. On Windows the ACL the run
    // directory inherits says so already.
    // SAFETY: umask takes a mode and cannot fail.
    #[cfg(unix)]
    unsafe {
        libc::umask(0o077)
    };

    let spec = Spec::load(spec_path)?;
    let Some(serve_spec) = &spec.serve else {
        bail!(
            "{} has no serve table, so it is a spec for `enclo-shim run`",
            spec_path.display()
        );
    };
    let lock = adopt_lock(lock_fd, &serve_spec.lock_file)?;
    let origin = env::current_dir().ok();
    fs::create_dir_all(&spec.run_dir)
        .with_context(|| format!("creating {}", spec.run_dir.display()))?;
    // As in `one_shot`: the sockets are bound by their names alone.
    env::set_current_dir(&spec.run_dir)
        .with_context(|| format!("entering {}", spec.run_dir.display()))?;
    let setting = ServeSetting {
        start,
        spec_path,
        dir: Path::new(""),
        origin: origin.as_deref(),
        lock: lock_raw(&lock),
        signals: Some(signals),
        log: Some(spec.run_dir.join(files::SHIM_LOG)),
        #[cfg(test)]
        observer: None,
    };
    serve_in(&spec, serve_spec, &setting, launcher, deadlines)
}

/// This process's group, which the daemon ends when it must. Windows has
/// none, and there it is this process's id.
fn process_group() -> u32 {
    #[cfg(unix)]
    // SAFETY: getpgrp takes nothing and cannot fail.
    return unsafe { libc::getpgrp() } as u32;
    #[cfg(windows)]
    return std::process::id();
}

#[cfg(unix)]
fn lock_raw(lock: &Lock) -> RawFile {
    lock.as_raw_fd()
}

#[cfg(windows)]
fn lock_raw(lock: &Lock) -> RawFile {
    enclo_sys::fs::raw(lock)
}

/// The state file as it stands.
fn vm_state(jobs: &Jobs, phase: VmPhase, spec_path: &Path, ready_unix_ms: Option<u64>) -> VmState {
    let facts = jobs.facts();
    VmState {
        v: 1,
        state: phase,
        pid: facts.pid,
        vm_pid: facts.vm_pid,
        pgid: process_group(),
        started_unix_ms: facts.started_unix_ms,
        ready_unix_ms,
        boot_ms: facts.boot_ms,
        shim_version: env!("CARGO_PKG_VERSION").to_owned(),
        agent_version: facts.agent_version,
        ctl_protocol: enclo_ctl::CTL_PROTOCOL,
        idle_timeout_secs: jobs.config.idle_timeout.as_secs(),
        spec: spec_path.display().to_string(),
    }
}

fn net_counters(stats: StatsSnapshot) -> NetCounters {
    NetCounters {
        frames_from_guest: stats.frames_from_guest,
        frames_to_guest: stats.frames_to_guest,
        bytes_from_guest: stats.bytes_from_guest,
        bytes_to_guest: stats.bytes_to_guest,
        tcp_accepted: stats.tcp_accepted,
        tcp_denied: stats.tcp_denied,
        tcp_dial_failed: stats.tcp_dial_failed,
        tcp_bytes_up: stats.tcp_bytes_up,
        tcp_bytes_down: stats.tcp_bytes_down,
        dns_queries: stats.dns_queries,
        dns_answers: stats.dns_answers,
        dns_dropped: stats.dns_dropped,
        dns_refused: stats.dns_refused,
        dns_system: stats.dns_system,
    }
}

/// What the shutdown found out.
struct Down {
    reason: Reason,
    reply: ShutdownReply,
}

/// The serving supervisor from its sockets to its exit. `serve` is this
/// plus what only the real process does: the signal mask, the panic hook,
/// the umask, the lock and the move into the run directory.
fn serve_in(
    spec: &Spec,
    serve_spec: &ServeSpec,
    setting: &ServeSetting,
    launcher: &VmLauncher,
    deadlines: &Deadlines,
) -> Result<ExitCode> {
    let file = |name: &str| setting.dir.join(name);
    let started_unix_ms = jobs::now_unix_ms();

    let execs_dir = serve_spec.execs_dir.clone();
    let config = Config {
        sandbox: serve_spec.sandbox.clone(),
        execs_dir: execs_dir.clone(),
        used_file: serve_spec.used_file.clone(),
        max_execs: serve_spec.max_execs,
        keep_execs: serve_spec.keep_execs,
        kill_grace: Duration::from_millis(serve_spec.kill_grace_ms),
        give_up: deadlines.give_up,
        min_free_bytes: serve_spec.min_free_bytes,
        idle_timeout: Duration::from_secs(serve_spec.idle_timeout_secs),
        prune_age: Duration::from_secs(600),
    };
    let facts = Facts {
        pid: std::process::id(),
        started_unix_ms,
        ..Facts::default()
    };
    let space_of = execs_dir.clone();
    let space_fallback = spec.run_dir.clone();
    let jobs = Jobs::new(
        config,
        next_exec_number(&execs_dir),
        facts,
        Arc::new(Instant::now),
        Box::new(move || free_space(&space_of).or_else(|_| free_space(&space_fallback))),
    );
    jobs.set_deadline(serve_spec.expires_at_unix);

    // Whatever goes wrong from here to the agent's ready is a boot that
    // failed, and ends the way every failed boot does: the waiters told,
    // last.json written, the VM process ended and the run directory tidied.
    let mut held = Held::default();
    let mux = match boot(spec, setting, launcher, deadlines, &jobs, &mut held) {
        Ok(mux) => mux,
        Err(error) => {
            return boot_failed(
                &jobs,
                held.vm.as_ref(),
                setting,
                deadlines,
                held.capture.as_ref(),
                error,
                held.connected,
            );
        }
    };
    let vm = held.vm.as_ref().expect("a VM that booted was launched");

    // What the last VM left behind: its commands that never got a result,
    // and the files of 0.1.0 that nothing reads any more.
    let lost = finalise_lost(&execs_dir, &serve_spec.sandbox);
    if lost > 0 {
        say!("enclo-shim: {lost} commands of an earlier boot were recorded as lost");
    }
    if let Some(sandbox_dir) = spec.run_dir.parent() {
        let _ = state::remove(&sandbox_dir.join("runner.pid"));
    }
    let _ = state::remove(&file(REPORT));
    let boot_ms = millis(mux.marks.ready - setting.start);
    jobs.serving(Arc::clone(&mux), boot_ms);
    write_state(&jobs, setting, VmPhase::Running, Some(jobs::now_unix_ms()));
    jobs.touch_used();
    say!("enclo-shim: the sandbox is up after {boot_ms} ms");

    let end = jobs.wait_end();
    let down = shut_down(&jobs, &mux, vm, end, deadlines, &|phase, ready| {
        write_state(&jobs, setting, phase, ready)
    });
    let last = LastShutdown {
        v: 1,
        reason: down.reason,
        clean: down.reply.clean,
        forced: down.reply.forced,
        detail: down.reply.detail.clone(),
        started_unix_ms,
        ended_unix_ms: jobs::now_unix_ms(),
        uptime_ms: setting.start.elapsed().as_millis() as u64,
        boot_ms: Some(boot_ms),
        execs_total: jobs.execs_total(),
        net: held.stack.as_ref().map(|s| net_counters(s.stats())),
    };
    finish(&jobs, setting, &last, down.reply);
    Ok(ExitCode::SUCCESS)
}

/// What the boot set up that must last as long as the VM, or be undone
/// when the boot fails part of the way.
#[derive(Default)]
struct Held {
    capture: Option<console::Capture>,
    stack: Option<enclo_net::Handle>,
    /// The lifeline's write end. The VM process lives while it is open.
    lifeline: Option<Lifeline>,
    vm: Option<Vm>,
    /// The agent dialled in, so the guest may have the disk mounted.
    connected: bool,
}

/// Writes vm.json as it stands. A failure is told and does not stop the
/// supervisor: the file is advice to whoever looks, never the truth.
fn write_state(jobs: &Jobs, setting: &ServeSetting, phase: VmPhase, ready: Option<u64>) {
    if let Err(e) = state::write_vm_state(
        setting.dir,
        &vm_state(jobs, phase, setting.spec_path, ready),
    ) {
        say!("enclo-shim: writing {}: {e}", files::VM_STATE);
    }
}

/// The boot of a serving supervisor, from its sockets to the agent's
/// ready. What it sets up goes into `held` as it goes, so that a failure
/// at any step knows what there is to undo.
fn boot(
    spec: &Spec,
    setting: &ServeSetting,
    launcher: &VmLauncher,
    deadlines: &Deadlines,
    jobs: &Arc<Jobs>,
    held: &mut Held,
) -> Result<Arc<Mux>> {
    let file = |name: &str| setting.dir.join(name);

    // Both sockets before the boot: the agent dials as soon as it starts,
    // and a client may ask for the status while the VM boots.
    remove_stale(&file(AGENT_SOCKET), "a stale agent socket")?;
    let agent_listener =
        UnixListener::bind(file(AGENT_SOCKET)).context("binding the agent socket")?;
    enclo_sys::fs::set_mode(&file(AGENT_SOCKET), 0o600)
        .context("making the agent socket private")?;
    let ctl_listener = ctl::bind(setting.dir)?;
    ctl::start(ctl_listener, Arc::clone(jobs)).context("starting the control socket")?;

    let signals = match setting.signals {
        Some(set) => {
            let jobs = Arc::clone(jobs);
            let thread = on_stop_signals(set, move |name| {
                if jobs.end().is_none() {
                    say!("enclo-shim: got {name}, so the VM is shut down");
                }
                jobs.request_shutdown(Reason::Signal, POWEROFF_GRACE_MS);
            })
            .context("starting the signals thread")?;
            Some(thread)
        }
        None => None,
    };
    #[cfg(all(test, unix))]
    if let Some(observer) = &setting.observer {
        use std::os::unix::thread::JoinHandleExt;
        // A number on this host and a pointer on others.
        #[allow(clippy::unnecessary_cast)]
        let _ = observer.send(Observer {
            jobs: Arc::clone(jobs),
            signals: signals.as_ref().map(|t| t.as_pthread_t() as u64),
        });
    }
    drop(signals);

    write_state(jobs, setting, VmPhase::Booting, None);

    remove_stale(&file(ENTER_MARK), "the previous run's mark")?;
    held.capture = Some(
        console::capture(&file(CONSOLE_PIPE), &file(CONSOLE_LOG))
            .context("setting up the guest console")?,
    );
    let (stack, net_link) = network(spec)?.unzip();
    held.stack = stack;
    let gone = Arc::new(Flag::new().context("creating the flag for the VM's end")?);
    let launched = launch(
        launcher,
        setting.spec_path,
        setting.origin,
        net_link,
        Some(setting.lock),
    )?;
    held.lifeline = Some(launched.lifeline);
    let vm = {
        let jobs = Arc::clone(jobs);
        Vm::watch(launched.child, Arc::clone(&gone), move || {
            jobs.request_shutdown(Reason::VmDied, 0);
        })?
    };
    jobs.set_vm_pid(vm.pid as u32);
    held.vm = Some(vm);
    write_state(jobs, setting, VmPhase::Booting, None);
    timers::start(
        Timer::new(Arc::clone(jobs), Some(setting.lock), setting.log.clone()),
        deadlines.tick,
    )
    .context("starting the timer")?;

    let boot = Boot::new(
        spec.boot_timeout_secs
            .map_or(deadlines.boot, Duration::from_secs),
        Some(gone),
    );
    let link = Session::accept(&agent_listener, &boot)?;
    held.connected = true;
    let session = Session::greet(link, spec, &boot)?;
    let jobs = Arc::clone(jobs);
    // The link ending while the VM serves is the guest going down. What it
    // was is decided once the VM process has ended.
    Mux::start(session, move || jobs.request_shutdown(Reason::Guest, 0))
}

/// The shutdown routine, from the request to the VM process's end. It runs
/// once, on the main thread, whoever asked for it.
fn shut_down(
    jobs: &Jobs,
    mux: &Mux,
    vm: &Vm,
    end: End,
    deadlines: &Deadlines,
    write_state: &dyn Fn(VmPhase, Option<u64>),
) -> Down {
    write_state(VmPhase::Stopping, None);
    let mut problems = Vec::new();
    let mut bye = None;
    // A VM process that died took the agent with it. Its link may not have
    // been seen to close yet, and a power-off sent down it would mark the
    // commands it ended as ended by a shutdown, which nobody asked for.
    let link_up = !mux.ended() && end.reason != Reason::VmDied;
    if link_up {
        // A frozen disk cannot be unmounted. The agent thaws first too,
        // and this one is for the holder's sake: it learns the freeze is
        // over.
        if jobs.thaw_for_shutdown()
            && let Err(e) = mux.thaw()
        {
            problems.push(format!("thawing the disk: {e:#}"));
        }
        let extra = if mux.unhealthy() {
            deadlines.poweroff_unhealthy
        } else {
            deadlines.poweroff
        };
        let patience = Duration::from_millis(end.grace_ms.into()) + extra;
        match mux.poweroff(end.grace_ms, patience) {
            Ok(said) => bye = Some(said),
            Err(e) => problems.push(format!("{e:#}")),
        }
    }
    mux.close();
    let patience = if bye.is_some() || !link_up {
        deadlines.stop
    } else {
        deadlines.stop.min(deadlines.stop_without_bye)
    };
    let status = vm.wait(patience);
    let forced = status.is_none();
    if forced {
        say!(
            "enclo-shim: the VM process did not end within {}s, so it is killed",
            patience.as_secs_f64()
        );
        vm.kill();
    }
    // Each running job has its exit, or sees the link closed, and writes
    // its record now.
    if !jobs.wait_idle(Duration::from_secs(5)) {
        say!("enclo-shim: some commands did not write their records in time");
    }
    let reason = match end.reason {
        // Nobody asked: the guest went down by itself, or its process died.
        Reason::Guest | Reason::VmDied => match status {
            Some(status) if status.success() => Reason::Guest,
            _ => Reason::VmDied,
        },
        reason => reason,
    };
    if let Some(bye) = &bye
        && !bye.detail.is_empty()
    {
        problems.insert(0, session::printable(&bye.detail));
    }
    Down {
        reason,
        reply: ShutdownReply {
            clean: bye.as_ref().is_some_and(|b| b.clean),
            forced,
            detail: problems.join("; "),
        },
    }
}

/// The last steps of every way a serving supervisor ends: the record of
/// the end, the files that only mean something while the VM is up, and
/// the reply to whoever asked for the shutdown.
fn finish(jobs: &Jobs, setting: &ServeSetting, last: &LastShutdown, reply: ShutdownReply) {
    let file = |name: &str| setting.dir.join(name);
    jobs.touch_used();
    // A sandbox that was removed has nowhere to write to. That is not
    // worth a word.
    if let Err(e) = state::write_last(setting.dir, last)
        && last.reason != Reason::Removed
    {
        say!("enclo-shim: writing {}: {e}", files::LAST_SHUTDOWN);
    }
    for name in [
        files::CTL_SOCKET,
        AGENT_SOCKET,
        files::VM_STATE,
        CONSOLE_PIPE,
    ] {
        let _ = state::remove(&file(name));
    }
    say!(
        "enclo-shim: the sandbox is down, reason {}, {}",
        last.reason.as_str(),
        if reply.clean { "clean" } else { "not clean" }
    );
    jobs.gone(reply);
    let deadline = Instant::now() + REPLY_PATIENCE;
    while jobs.repliers.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

/// A boot that failed: the waiters are told why in this process's own
/// words, never the guest console's, and the VM is ended. `vm` and
/// `capture` are what the boot got as far as setting up.
fn boot_failed(
    jobs: &Jobs,
    vm: Option<&Vm>,
    setting: &ServeSetting,
    deadlines: &Deadlines,
    capture: Option<&console::Capture>,
    error: anyhow::Error,
    connected: bool,
) -> Result<ExitCode> {
    say!("enclo-shim: {error:#}");
    jobs.boot_failed(format!("the sandbox did not boot: {error:#}"));
    // A guest that got as far as its agent may have the disk mounted, and
    // unmounts it now that the connection is gone. See `supervise`.
    let patience = if connected || session::went_away(&error) {
        deadlines.stop
    } else {
        Duration::ZERO
    };
    let forced = vm.is_some_and(|vm| {
        let ended = vm.wait(patience).is_some();
        if !ended {
            vm.kill();
        }
        !ended
    });
    if let Some(capture) = capture {
        capture.settle();
        print_console_tail(&setting.dir.join(CONSOLE_LOG));
    }
    let facts = jobs.facts();
    let reply = ShutdownReply {
        clean: false,
        forced,
        detail: format!("{error:#}"),
    };
    let last = LastShutdown {
        v: 1,
        reason: Reason::BootFailed,
        clean: false,
        forced: reply.forced,
        detail: reply.detail.clone(),
        started_unix_ms: facts.started_unix_ms,
        ended_unix_ms: jobs::now_unix_ms(),
        uptime_ms: setting.start.elapsed().as_millis() as u64,
        boot_ms: None,
        execs_total: 0,
        net: None,
    };
    finish(jobs, setting, &last, reply);
    Ok(ExitCode::from(1))
}

// These drive the supervisor with shell scripts standing in for the VM
// process, which Windows does not have.
#[cfg(all(test, unix))]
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
            kill_grace: Duration::from_millis(150),
            give_up: Duration::from_millis(300),
            stop_without_bye: Duration::from_millis(300),
            poweroff_unhealthy: Duration::from_millis(300),
            tick: Duration::from_millis(20),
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

    mod serving {
        use std::sync::mpsc::channel;

        use enclo_ctl::{ExecRecord, Status};
        use serde_json::Value;

        use super::*;
        use crate::jobs::tests::{AgentLog, AgentOptions, play_agent};

        /// A sandbox directory for a serving supervisor, with its run
        /// directory, lock and execs inside it. Under /tmp, so the sockets'
        /// paths fit.
        fn serve_dir(name: &str, serve_extra: &str) -> PathBuf {
            let dir = PathBuf::from(format!("/tmp/enclo-sv-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("execs")).unwrap();
            for image in ["system", "root", "disk", "lock"] {
                fs::write(dir.join(image), b"").unwrap();
            }
            let text = format!(
                r#"{{ "system_image": "system", "root_image": "root", "writable_disk": "disk",
                      "run_dir": "{dir}/run",
                      "serve": {{ "sandbox": "sb_k3m9x2pq", "execs_dir": "{dir}/execs",
                                  "lock_file": "{dir}/lock", "used_file": "{dir}/used",
                                  "kill_grace_ms": 150 {serve_extra} }} }}"#,
                dir = dir.display()
            );
            fs::write(dir.join("spec.json"), text).unwrap();
            dir
        }

        struct Served {
            dir: PathBuf,
            jobs: Arc<Jobs>,
            signals: Option<u64>,
            run: Option<thread::JoinHandle<Result<ExitCode>>>,
            log: Option<Arc<AgentLog>>,
            _lock: OwnedFd,
        }

        impl Served {
            fn ended(&mut self) -> ExitCode {
                self.run
                    .take()
                    .unwrap()
                    .join()
                    .unwrap()
                    .expect("the supervisor failed")
            }

            fn last(&self) -> LastShutdown {
                state::read_json(&run(&self.dir).join(files::LAST_SHUTDOWN)).expect("no last.json")
            }

            fn record(&self, exec: u64) -> ExecRecord {
                let path = self
                    .dir
                    .join("execs")
                    .join(exec.to_string())
                    .join(files::RESULT);
                state::read_json(&path).expect("no result.json")
            }

            fn serving(&self) {
                let deadline = Instant::now() + Duration::from_secs(5);
                while self.jobs.phase() != jobs::Phase::Serving {
                    assert!(Instant::now() < deadline, "never served");
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }

        impl Drop for Served {
            fn drop(&mut self) {
                if let Some(run) = self.run.take() {
                    self.jobs.request_shutdown(Reason::Stop, 0);
                    let _ = run.join();
                }
                let _ = fs::remove_dir_all(&self.dir);
            }
        }

        /// The run directory of the sandbox directory `dir`.
        fn run(dir: &Path) -> PathBuf {
            dir.join("run")
        }

        /// Starts a serving supervisor on `dir` with `script` for the VM
        /// process, and a stand-in agent with `agent` when it is given.
        fn start(dir: &Path, script: &'static str, agent: Option<AgentOptions>) -> Served {
            let shown = dir.to_owned();
            start_with(
                dir,
                move |_| {
                    let mut command = Command::new("/bin/sh");
                    command.arg("-c").arg(script).arg("sh").arg(&shown);
                    command
                },
                agent,
            )
        }

        /// As [`start`], with `build` making the VM process's command.
        fn start_with(
            dir: &Path,
            build: impl Fn(&Path) -> Command + Send + 'static,
            agent: Option<AgentOptions>,
        ) -> Served {
            let spec_path = dir.join("spec.json");
            let lock = adopt_lock(None, &dir.join("lock")).unwrap();
            let lock_fd = lock.as_raw_fd();
            let (tx, rx) = channel();
            fs::create_dir_all(run(dir)).unwrap();
            let serving = {
                let dir = dir.to_owned();
                thread::spawn(move || {
                    let blocked = block_stop_signals().unwrap();
                    let spec = Spec::load(&spec_path).unwrap();
                    let launcher = VmLauncher::new(build);
                    let run_dir = run(&dir);
                    let setting = ServeSetting {
                        start: Instant::now(),
                        spec_path: &spec_path,
                        dir: &run_dir,
                        origin: None,
                        lock: lock_fd,
                        signals: Some(blocked),
                        log: None,
                        observer: Some(tx),
                    };
                    let served = serve_in(
                        &spec,
                        spec.serve.as_ref().unwrap(),
                        &setting,
                        &launcher,
                        &deadlines(),
                    );
                    // SAFETY: the set came from `block_stop_signals`, and the
                    // call keeps no pointer to it.
                    unsafe {
                        libc::pthread_sigmask(libc::SIG_UNBLOCK, &blocked, std::ptr::null_mut())
                    };
                    served
                })
            };
            let observer = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let log = agent.map(|options| {
                let stream = dial(&run(dir).join(AGENT_SOCKET));
                play_agent(stream, true, options).0
            });
            Served {
                dir: dir.to_owned(),
                jobs: observer.jobs,
                signals: observer.signals,
                run: Some(serving),
                log,
                _lock: lock,
            }
        }

        fn dial(socket: &Path) -> UnixStream {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match UnixStream::connect(socket) {
                    Ok(stream) => return stream,
                    Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("{} never listened: {e}", socket.display()),
                }
            }
        }

        /// The stand-in agent's own way of stopping the VM process.
        fn stops_vm(dir: &Path) -> AgentOptions {
            let stop = dir.join("stop");
            AgentOptions {
                after_bye: Some(Arc::new(move || {
                    let _ = fs::write(&stop, b"");
                })),
                ..AgentOptions::default()
            }
        }

        /// Sends one request on a new connection and reads its reply.
        fn ask(dir: &Path, request: Value) -> (UnixStream, Value) {
            let mut conn = dial(&run(dir).join(files::CTL_SOCKET));
            conn.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            enclo_ctl::write_json(&mut conn, &request).unwrap();
            let reply = next(&mut conn);
            (conn, reply)
        }

        fn next(conn: &mut UnixStream) -> Value {
            loop {
                match enclo_ctl::read_frame(conn).unwrap() {
                    enclo_ctl::Frame::Json(value) => return value,
                    enclo_ctl::Frame::Data { .. } => {}
                    enclo_ctl::Frame::Eof => panic!("the connection closed"),
                }
            }
        }

        fn exec(argv: &[&str]) -> Value {
            json!({"v": 1, "op": "exec", "commands": [{"argv": argv, "timeout_secs": 10}]})
        }

        /// Whether the run directory of `dir` has nothing called `name`.
        fn gone(dir: &Path, name: &str) -> bool {
            !run(dir).join(name).exists()
        }

        #[test]
        fn execs_run_side_by_side_and_a_shutdown_is_clean_and_tidy() {
            let _turn = one_at_a_time();
            let dir = serve_dir("serve", "");
            let mut served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();

            let (_, status) = ask(&dir, json!({"v": 1, "op": "status"}));
            assert_eq!(status["ok"], true);
            assert_eq!(status["state"], "running");
            assert_eq!(status["sandbox"], "sb_k3m9x2pq");
            // vm.json is written just after the state changes, so a slow
            // host can answer `running` before the file says so.
            let deadline = Instant::now() + Duration::from_secs(5);
            let state = loop {
                let state: VmState = state::read_json(&run(&dir).join(files::VM_STATE)).unwrap();
                if state.state == VmPhase::Running || Instant::now() >= deadline {
                    break state;
                }
                thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(state.state, VmPhase::Running);
            assert_eq!(state.vm_pid, Some(pid_in(&dir) as u32));

            let (mut slow, first) = ask(&dir, exec(&["sleep", "400"]));
            assert_eq!(first["ok"], true);
            assert_eq!(first["exec"], 1);
            assert!(first["boot_ms"].is_f64(), "{first}");
            let started = Instant::now();
            let (mut quick, second) = ask(&dir, exec(&["echo", "beside"]));
            assert_eq!(second["exec"], 2);
            assert!(second["boot_ms"].is_null());
            let event = next(&mut quick);
            assert!(started.elapsed() < Duration::from_millis(300));
            assert_eq!(event["event"], "exit");
            assert_eq!(event["result"]["exit_code"], 0);
            assert_eq!(
                fs::read_to_string(dir.join("execs/2/stdout")).unwrap(),
                "beside\n"
            );
            assert_eq!(next(&mut slow)["result"]["status"], "exited");

            let (_, down) = ask(&dir, json!({"v": 1, "op": "shutdown", "grace_ms": 0}));
            assert_eq!(down["ok"], true);
            assert_eq!(
                (down["clean"].clone(), down["forced"].clone()),
                (json!(true), json!(false))
            );
            assert_eq!(served.ended(), ExitCode::SUCCESS);
            let last = served.last();
            assert_eq!(last.reason, Reason::Stop);
            assert!(last.clean && !last.forced);
            assert_eq!(last.execs_total, 2);
            for name in [
                files::CTL_SOCKET,
                AGENT_SOCKET,
                files::VM_STATE,
                CONSOLE_PIPE,
            ] {
                assert!(gone(&dir, name), "{name} is left");
            }
            assert!(!exists(pid_in(&dir)), "the VM process is still there");
            assert!(dir.join("used").exists());
            let log = served.log.as_ref().unwrap();
            let poweroff = crate::mux::lock(&log.frames)
                .iter()
                .find_map(|f| match &f.body {
                    Some(enclo_proto::Body::Poweroff(p)) => Some(p.grace_ms),
                    _ => None,
                });
            assert_eq!(poweroff, Some(0));
        }

        #[test]
        fn sigterm_runs_the_clean_sequence() {
            let _turn = one_at_a_time();
            let dir = serve_dir("sigterm", "");
            let mut served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let (mut running, _) = ask(&dir, exec(&["sleep", "5000"]));
            // SAFETY: the thread never returns, so the handle names it.
            let sent = unsafe { libc::pthread_kill(served.signals.unwrap() as _, libc::SIGTERM) };
            assert_eq!(sent, 0);
            let event = next(&mut running);
            assert_eq!(event["result"]["status"], "sandbox_stopped");
            assert_eq!(event["result"]["ended_by"], "shutdown");
            assert_eq!(event["result"]["exit_code"], 125);
            assert_eq!(
                event["result"]["error"],
                enclo_ctl::SHUT_DOWN_TEXT,
                "{event}"
            );
            assert_eq!(served.ended(), ExitCode::SUCCESS);
            let last = served.last();
            assert_eq!(last.reason, Reason::Signal);
            assert!(last.clean && !last.forced);
            let kinds = served.log.as_ref().unwrap().kinds();
            assert_eq!(kinds.last(), Some(&"poweroff"), "{kinds:?}");
        }

        #[test]
        fn a_missing_bye_ends_in_sigkill_of_the_child_with_forced_true() {
            let _turn = one_at_a_time();
            let dir = serve_dir("nobye", "");
            let options = AgentOptions {
                no_bye: true,
                ..AgentOptions::default()
            };
            let mut served = start(
                &dir,
                r#"echo $$ > "$1/vm.pid"; exec sleep 1000"#,
                Some(options),
            );
            served.serving();
            let (_, down) = ask(&dir, json!({"v": 1, "op": "shutdown", "grace_ms": 0}));
            assert_eq!(down["forced"], true);
            assert_eq!(down["clean"], false);
            assert!(
                down["detail"]
                    .as_str()
                    .unwrap()
                    .contains("did not finish powering off"),
                "{down}"
            );
            // Only that it ended matters here, not its status.
            let _ = served.ended();
            assert!(served.last().forced);
            assert!(!exists(pid_in(&dir)));
        }

        #[test]
        fn a_vm_process_that_dies_marks_its_running_jobs_sandbox_stopped() {
            let _turn = one_at_a_time();
            let dir = serve_dir("vmdied", "");
            let mut served = start(&dir, UNTIL_STOPPED, Some(AgentOptions::default()));
            served.serving();
            let (mut running, reply) = ask(&dir, exec(&["sleep", "5000"]));
            assert_eq!(reply["ok"], true);
            // SAFETY: kill takes no pointers, and the stand-in is alive.
            unsafe { libc::kill(pid_in(&dir), libc::SIGKILL) };
            let event = next(&mut running);
            assert_eq!(event["result"]["status"], "sandbox_stopped");
            assert_eq!(event["result"]["exit_code"], 125);
            assert_eq!(event["result"]["error_code"], "unavailable");
            assert_eq!(event["result"]["ended_by"], Value::Null);
            let _ = served.ended();
            let last = served.last();
            assert_eq!(last.reason, Reason::VmDied);
            assert!(!last.clean);
            assert_eq!(served.record(1).status, Status::SandboxStopped);
        }

        #[test]
        fn a_guest_that_stops_by_itself_is_the_guests_doing() {
            let _turn = one_at_a_time();
            let dir = serve_dir("guest", "");
            let mut served = start(&dir, UNTIL_STOPPED, Some(AgentOptions::default()));
            served.serving();
            fs::write(dir.join("stop"), b"").unwrap();
            let _ = served.ended();
            assert_eq!(served.last().reason, Reason::Guest);
        }

        #[test]
        fn lost_exec_directories_are_finalised_at_boot_and_numbers_continue() {
            let _turn = one_at_a_time();
            let dir = serve_dir("lost", "");
            fs::create_dir_all(dir.join("execs/3")).unwrap();
            fs::create_dir_all(dir.join("execs/5")).unwrap();
            fs::write(dir.join("execs/5/result.json"), b"{}").unwrap();
            fs::write(dir.join("runner.pid"), b"1 1").unwrap();
            fs::create_dir_all(run(&dir)).unwrap();
            fs::write(run(&dir).join(REPORT), b"{}").unwrap();
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let lost = served.record(3);
            assert_eq!(lost.error.as_deref(), Some(enclo_ctl::LOST_TEXT));
            assert!(!dir.join("runner.pid").exists());
            assert!(gone(&dir, REPORT));
            let (_, reply) = ask(&dir, exec(&["echo"]));
            assert_eq!(reply["exec"], 6);
        }

        #[test]
        fn an_unlinked_lock_file_ends_the_supervisor() {
            let _turn = one_at_a_time();
            let dir = serve_dir("unlinked", "");
            let mut served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            fs::remove_file(dir.join("lock")).unwrap();
            assert_eq!(served.ended(), ExitCode::SUCCESS);
            assert_eq!(served.last().reason, Reason::Removed);
            let log = served.log.as_ref().unwrap();
            let grace = crate::mux::lock(&log.frames)
                .iter()
                .find_map(|f| match &f.body {
                    Some(enclo_proto::Body::Poweroff(p)) => Some(p.grace_ms),
                    _ => None,
                });
            assert_eq!(grace, Some(0));
        }

        #[test]
        fn the_idle_timeout_stops_it_and_zero_keeps_it() {
            let _turn = one_at_a_time();
            let dir = serve_dir("idle", r#", "idle_timeout_secs": 1"#);
            let mut served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let started = Instant::now();
            let _ = served.ended();
            assert!(started.elapsed() >= Duration::from_millis(900));
            assert_eq!(served.last().reason, Reason::Idle);
            drop(served);

            let dir = serve_dir("idle0", r#", "idle_timeout_secs": 0"#);
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            thread::sleep(Duration::from_millis(1200));
            assert_eq!(served.jobs.phase(), jobs::Phase::Serving);
        }

        #[test]
        fn a_boot_failure_answers_a_waiting_exec_with_unavailable() {
            let _turn = one_at_a_time();
            let dir = serve_dir("bootfail", "");
            let mut served = start(&dir, r#"echo $$ > "$1/vm.pid"; sleep 0.3; exit 1"#, None);
            let (_, reply) = ask(&dir, exec(&["echo"]));
            assert_eq!(reply["ok"], false);
            assert_eq!(reply["code"], "unavailable");
            let message = reply["message"].as_str().unwrap();
            assert!(message.starts_with("the sandbox did not boot"), "{message}");
            assert_eq!(served.ended(), ExitCode::from(1));
            assert_eq!(served.last().reason, Reason::BootFailed);
            assert!(gone(&dir, files::CTL_SOCKET));
        }

        #[test]
        fn a_stream_echoes_within_its_credit_and_another_exec_is_not_held_up() {
            let _turn = one_at_a_time();
            let dir = serve_dir("stream", "");
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let (mut conn, reply) = ask(
                &dir,
                json!({"v": 1, "op": "stream", "argv": ["cat"], "timeout_secs": 30}),
            );
            assert_eq!(reply["ok"], true, "{reply}");
            let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
            let mut sender = conn.try_clone().unwrap();
            let sent = data.clone();
            let writer = thread::spawn(move || {
                for chunk in sent.chunks(enclo_ctl::DATA_CHUNK) {
                    enclo_ctl::write_data(&mut sender, enclo_ctl::CHANNEL_STDIN, chunk).unwrap();
                }
                enclo_ctl::write_data(&mut sender, enclo_ctl::CHANNEL_STDIN, &[]).unwrap();
            });
            // Another exec answers while the stream runs.
            let started = Instant::now();
            let (mut quick, _) = ask(&dir, exec(&["echo", "meanwhile"]));
            assert_eq!(next(&mut quick)["result"]["exit_code"], 0);
            assert!(started.elapsed() < Duration::from_secs(1));

            let mut echoed = Vec::new();
            let event = loop {
                match enclo_ctl::read_frame(&mut conn).unwrap() {
                    enclo_ctl::Frame::Data { channel, bytes } => {
                        assert_eq!(channel, enclo_ctl::CHANNEL_STDOUT);
                        echoed.extend(bytes);
                    }
                    enclo_ctl::Frame::Json(event) => break event,
                    enclo_ctl::Frame::Eof => panic!("closed before the exit"),
                }
            };
            writer.join().unwrap();
            assert_eq!(event["result"]["exit_code"], 0, "{event}");
            assert!(echoed == data, "{} bytes came back", echoed.len());
            let log = served.log.as_ref().unwrap();
            assert!(!log.stdin_overrun.load(std::sync::atomic::Ordering::SeqCst));
        }

        #[test]
        fn a_stream_client_that_stops_reading_holds_up_no_other_exec() {
            let _turn = one_at_a_time();
            let dir = serve_dir("stuckclient", "");
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            // Sixty-four megabytes the client never reads.
            let (_unread, reply) = ask(
                &dir,
                json!({"v": 1, "op": "stream", "argv": ["flood", "1024"], "timeout_secs": 30}),
            );
            assert_eq!(reply["ok"], true);
            thread::sleep(Duration::from_millis(200));
            for _ in 0..3 {
                let started = Instant::now();
                let (mut quick, _) = ask(&dir, exec(&["echo", "through"]));
                assert_eq!(next(&mut quick)["result"]["exit_code"], 0);
                assert!(started.elapsed() < Duration::from_secs(1));
            }
            drop(served);
        }

        #[test]
        fn a_stream_client_that_disconnects_gets_its_exec_signalled() {
            let _turn = one_at_a_time();
            let dir = serve_dir("abandoned", "");
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let (conn, reply) = ask(
                &dir,
                json!({"v": 1, "op": "stream", "argv": ["sleep", "10000"]}),
            );
            let exec = reply["exec"].as_u64().unwrap();
            drop(conn);
            let job = served.jobs.job(exec).unwrap();
            let record = job
                .wait_done(Instant::now() + Duration::from_secs(5))
                .expect("the stream was not ended");
            assert_eq!(record.ended_by, Some(enclo_ctl::EndedBy::Kill));
            assert_eq!(record.exit_code, 143);
            let log = served.log.as_ref().unwrap();
            assert_eq!(log.signals_on(1), [libc::SIGTERM]);
        }

        /// Sends `data` and the end of stdin on a stream connection.
        fn send_all(conn: &mut UnixStream, data: &[u8]) {
            for chunk in data.chunks(enclo_ctl::DATA_CHUNK) {
                enclo_ctl::write_data(conn, enclo_ctl::CHANNEL_STDIN, chunk).unwrap();
            }
            enclo_ctl::write_data(conn, enclo_ctl::CHANNEL_STDIN, &[]).unwrap();
        }

        /// Reads a stream's stdout up to its exit event.
        fn read_to_exit(conn: &mut UnixStream) -> (Vec<u8>, Value) {
            let mut echoed = Vec::new();
            loop {
                match enclo_ctl::read_frame(conn).unwrap() {
                    enclo_ctl::Frame::Data { bytes, .. } => echoed.extend(bytes),
                    enclo_ctl::Frame::Json(event) => return (echoed, event),
                    enclo_ctl::Frame::Eof => panic!("closed before the exit"),
                }
            }
        }

        #[test]
        fn a_stream_client_that_half_closes_after_its_stdin_still_gets_the_rest() {
            let _turn = one_at_a_time();
            let dir = serve_dir("halfclose", "");
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let (mut conn, reply) = ask(
                &dir,
                json!({"v": 1, "op": "stream", "argv": ["cat", "linger", "400"], "timeout_secs": 30}),
            );
            assert_eq!(reply["ok"], true, "{reply}");
            let data = vec![b'h'; 32000];
            send_all(&mut conn, &data);
            conn.shutdown(std::net::Shutdown::Write).unwrap();
            let (echoed, event) = read_to_exit(&mut conn);
            assert_eq!(event["result"]["status"], "exited", "{event}");
            assert_eq!(event["result"]["ended_by"], Value::Null);
            let mut wanted = data;
            wanted.extend(b"done\n");
            assert!(echoed == wanted, "{} bytes came back", echoed.len());
            assert!(served.log.as_ref().unwrap().signals_on(1).is_empty());

            // A client that goes away altogether after its stdin is still
            // taken for gone.
            let (mut conn, reply) = ask(
                &dir,
                json!({"v": 1, "op": "stream", "argv": ["cat", "linger", "60000"]}),
            );
            let exec = reply["exec"].as_u64().unwrap();
            send_all(&mut conn, b"bye");
            thread::sleep(Duration::from_millis(100));
            drop(conn);
            let record = served
                .jobs
                .job(exec)
                .unwrap()
                .wait_done(Instant::now() + Duration::from_secs(5))
                .expect("the stream was not ended");
            assert_eq!(record.ended_by, Some(enclo_ctl::EndedBy::Kill));
        }

        #[test]
        fn the_65th_connection_gets_quota_exceeded_and_a_closed_one_frees_its_place() {
            let _turn = one_at_a_time();
            let dir = serve_dir("connections", "");
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            // Connections that say nothing hold their place for the time a
            // request may take.
            let mut quiet: Vec<UnixStream> = (0..ctl::MAX_CONNECTIONS)
                .map(|_| dial(&run(&dir).join(files::CTL_SOCKET)))
                .collect();
            let (_, refused) = ask(&dir, json!({"v": 1, "op": "status"}));
            assert_eq!(refused["code"], "quota_exceeded", "{refused}");
            drop(quiet.pop());
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let (_, status) = ask(&dir, json!({"v": 1, "op": "status"}));
                if status["ok"] == true {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the place never came back: {status}"
                );
                thread::sleep(Duration::from_millis(10));
            }
            drop(quiet);
            drop(served);
        }

        #[test]
        fn a_boot_that_fails_after_the_control_socket_is_up_ends_as_a_failed_boot() {
            let _turn = one_at_a_time();
            // Before the VM starts: the console pipe cannot be made.
            let dir = serve_dir("consolefail", "");
            fs::create_dir_all(run(&dir).join(CONSOLE_PIPE).join("in-the-way")).unwrap();
            fs::write(
                run(&dir).join(files::LAST_SHUTDOWN),
                br#"{"v":1,"reason":"idle"}"#,
            )
            .unwrap();
            let mut served = start(&dir, UNTIL_STOPPED, None);
            assert_eq!(served.ended(), ExitCode::from(1));
            let last = served.last();
            assert_eq!(last.reason, Reason::BootFailed);
            assert!(last.detail.contains("console"), "{}", last.detail);
            for name in [files::CTL_SOCKET, AGENT_SOCKET, files::VM_STATE] {
                assert!(gone(&dir, name), "{name} is left");
            }
            drop(served);

            // At the VM's start: there is no such program. A waiting exec
            // is told why.
            let dir = serve_dir("launchfail", "");
            let mut served = start_with(&dir, |_| Command::new("/nonexistent/enclo-shim-vm"), None);
            let (_, reply) = ask(&dir, exec(&["echo"]));
            assert_eq!(reply["code"], "unavailable", "{reply}");
            assert!(
                reply["message"]
                    .as_str()
                    .unwrap()
                    .contains("starting the VM process"),
                "{reply}"
            );
            assert_eq!(served.ended(), ExitCode::from(1));
            assert_eq!(served.last().reason, Reason::BootFailed);
            for name in [files::CTL_SOCKET, AGENT_SOCKET, files::VM_STATE] {
                assert!(gone(&dir, name), "{name} is left");
            }
        }

        #[test]
        fn a_freeze_is_thawed_when_its_connection_drops() {
            let _turn = one_at_a_time();
            let dir = serve_dir("freezedrop", "");
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let (conn, reply) = ask(&dir, json!({"v": 1, "op": "freeze", "timeout_ms": 10000}));
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(ask(&dir, json!({"v": 1, "op": "status"})).1["frozen"], true);
            let (_, second) = ask(&dir, json!({"v": 1, "op": "freeze", "timeout_ms": 100}));
            assert_eq!(
                (second["code"].clone(), second["retry"].clone()),
                (json!("conflict"), json!(true))
            );
            drop(conn);
            let deadline = Instant::now() + Duration::from_secs(5);
            while ask(&dir, json!({"v": 1, "op": "status"})).1["frozen"] == true {
                assert!(Instant::now() < deadline, "still frozen");
                thread::sleep(Duration::from_millis(10));
            }
            let kinds = served.log.as_ref().unwrap().kinds();
            assert!(kinds.contains(&"fs thaw"), "{kinds:?}");
        }

        #[test]
        fn a_thaw_says_whether_the_freeze_held() {
            let _turn = one_at_a_time();
            let dir = serve_dir("freezeheld", "");
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let thaw = json!({"v": 1, "op": "thaw"});
            let (mut conn, _) = ask(&dir, json!({"v": 1, "op": "freeze", "timeout_ms": 5000}));
            enclo_ctl::write_json(&mut conn, &thaw).unwrap();
            assert_eq!(next(&mut conn)["held"], true);

            let (mut conn, _) = ask(&dir, json!({"v": 1, "op": "freeze", "timeout_ms": 100}));
            thread::sleep(Duration::from_millis(300));
            enclo_ctl::write_json(&mut conn, &thaw).unwrap();
            assert_eq!(next(&mut conn)["held"], false);
            let (_, refused) = ask(&dir, json!({"v": 1, "op": "freeze", "timeout_ms": 120001}));
            assert_eq!(refused["code"], "invalid_argument");
            drop(served);
        }

        #[test]
        fn kill_ends_one_exec_and_reports_it() {
            let _turn = one_at_a_time();
            let dir = serve_dir("killop", "");
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let (mut first, _) = ask(&dir, exec(&["sleep", "5000"]));
            let (mut second, _) = ask(&dir, exec(&["sleep", "500"]));
            let (_, killed) = ask(&dir, json!({"v": 1, "op": "kill", "exec": 1}));
            assert_eq!(killed["ended"], json!([1]), "{killed}");
            assert_eq!(killed["pending"], json!([]));
            assert_eq!(next(&mut first)["result"]["ended_by"], "kill");
            assert_eq!(next(&mut second)["result"]["exit_code"], 0);
            let (_, none) = ask(&dir, json!({"v": 1, "op": "kill", "exec": 9}));
            assert_eq!(none["code"], "not_found");
            let (_, wait) = ask(&dir, json!({"v": 1, "op": "wait", "exec": 1}));
            assert_eq!(wait["running"], false);
            drop(served);
        }

        #[test]
        fn a_request_of_an_unknown_version_is_not_supported() {
            let _turn = one_at_a_time();
            let dir = serve_dir("version", "");
            let served = start(&dir, UNTIL_STOPPED, Some(stops_vm(&dir)));
            served.serving();
            let (_, reply) = ask(&dir, json!({"v": 2, "op": "status"}));
            assert_eq!(reply["code"], "not_supported");
            assert_eq!(reply["supported"], json!([1, 1]));
            drop(served);
        }
    }
}
