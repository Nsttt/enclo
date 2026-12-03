//! The VM of a sandbox, as the client sees it: reaching its supervisor,
//! starting one when there is none, and stopping it.
//!
//! A sandbox that is up is two processes, the supervisor `enclo-shim serve`
//! and the VM process it starts, and they hold the sandbox's lock between
//! them for as long as either lives. The supervisor listens on
//! `run/ctl.sock`. Everything here goes through that socket, with the lock
//! and the files beside it to fall back on:
//!
//! - [`call`] sends one request to the supervisor, and starts the VM first
//!   when it is stopped and the caller wants that. Whoever takes the free
//!   lock is the one starter, so callers that arrive together share one
//!   boot.
//! - [`state`] reads what the VM is doing from the lock and `vm.json`
//!   alone, which costs no connection and is what `ls` shows.
//! - [`shutdown`] asks the supervisor to power off, and when it does not
//!   answer, ends its process group. That group is killed only when a
//!   process in it is recognisably this sandbox's: see [`is_ours`].
//!
//! What a supervisor does with a request is its own business, in
//! `crates/enclo-shim`. What a request and a reply look like is in
//! `enclo_ctl`.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use enclo_ctl::{
    Failure, LastShutdown, Reason, Request, ShutdownReply, ShutdownRequest, StatusReply, VmPhase,
    VmState, parse_reply,
};
use enclo_net::Policy;
use enclo_sys::fs::OpenOptionsExt;
use serde_json::{Value, json};

use crate::clock;
use crate::ctl::Conn;
use crate::error::{Code, coded, coded_retry};
use crate::exec;
use crate::files;
use crate::home::{Dist, Home, SandboxPaths};
use crate::id::SandboxId;
use crate::lock::{self, Lock};
use crate::store::{self, Meta};
use crate::units;

/// How long a command waits for its sandbox to be ready: a boot, or a
/// shutdown in progress followed by a boot.
pub const START_WAIT: Duration = Duration::from_secs(60);

/// How long one connect may take. A supervisor accepts at once, or not at
/// all.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Raised by the signal handler of `enclo exec` and `enclo run`. A call
/// that may boot, which is how a command is started, gives up once it is
/// set if it has not sent its request yet, so a command cancelled while its
/// sandbox boots or shuts down is never started. Other calls ignore it:
/// they are how an interrupted command is ended and its sandbox stopped.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// What [`call`] returns when [`INTERRUPTED`] was raised before its request
/// went out. Nothing was sent.
#[derive(Debug)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted before the request was sent")
    }
}

impl std::error::Error for Interrupted {}

/// How long after the lock was found held, with no supervisor to talk to,
/// a caller looks for a runner of enclo 0.1.0 holding it.
const OLD_RUNNER_AFTER: Duration = Duration::from_secs(2);

/// The idle timeout of a sandbox that names none, and the variable that
/// changes it.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 900;
pub const IDLE_TIMEOUT_VAR: &str = "ENCLO_IDLE_TIMEOUT_SECS";

/// How long `stop` waits for a supervisor that has not answered `status`
/// before it ends the processes itself. `status` is answered in every
/// phase, so one that cannot answer it is stuck.
const STATUS_PATIENCE: Duration = Duration::from_secs(5);
/// What `shutdown` adds to the grace for its own wait: the supervisor's
/// power-off timeout and its wait for the VM process, with room.
const SHUTDOWN_ALLOWANCE: Duration = Duration::from_secs(45);
/// How long the group kill waits for the lock after each signal.
const KILL_WAIT: Duration = Duration::from_secs(10);

/// Whether a call may boot the VM.
#[derive(Clone, Copy)]
pub enum Start<'a> {
    /// Boot it from this dist when it is stopped.
    IfStopped(&'a Dist),
    /// Only talk to one that is up.
    Never,
}

/// A request that was answered, with the connection it came on, which may
/// carry events and data next.
pub struct Called {
    pub conn: Conn,
    pub reply: Value,
}

/// Sends `request` to the sandbox's supervisor and returns its success.
/// A refusal is an error with the supervisor's code. With
/// [`Start::IfStopped`] a stopped sandbox is booted first. With
/// [`Start::Never`] `Ok(None)` means the sandbox is stopped.
///
/// `deadline` bounds every wait in here: for a boot, for a shutdown in
/// progress, for a copy or a removal that holds the lock.
pub fn call(
    home: &Home,
    id: &SandboxId,
    request: &Request,
    start: Start,
    deadline: Instant,
) -> Result<Option<Called>> {
    match start {
        Start::Never => call_with(home, id, request, None, deadline),
        Start::IfStopped(dist) => {
            let boot = |held: &Lock| boot(home, dist, id, held);
            call_with(home, id, request, Some(&boot), deadline)
        }
    }
}

/// What starts a VM: it runs with the lock held and must leave the lock to
/// the process it starts.
pub(crate) type Boot<'a> = &'a dyn Fn(&Lock) -> Result<()>;

/// [`call`] with the boot passed in, so the tests can count boots and boot
/// a stand-in.
pub(crate) fn call_with(
    home: &Home,
    id: &SandboxId,
    request: &Request,
    boot: Option<Boot>,
    deadline: Instant,
) -> Result<Option<Called>> {
    let cancel = boot.is_some().then_some(&INTERRUPTED);
    call_cancellable(home, id, request, boot, cancel, deadline)
}

/// [`call_with`] with the flag that cancels it passed in, so a test can
/// raise one of its own.
fn call_cancellable(
    home: &Home,
    id: &SandboxId,
    request: &Request,
    boot: Option<Boot>,
    cancel: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<Option<Called>> {
    let paths = home.sandbox(id);
    let run = paths.run_dir();
    // When this call started a boot, so a boot that failed is told by this
    // call and not tried again.
    let mut booted_at: Option<u64> = None;
    let mut held_since: Option<Instant> = None;
    let mut upgraded = false;
    let mut broken = 0;
    let mut pause = Duration::from_millis(2);
    let mut first = true;
    let cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
    loop {
        if cancelled() {
            return Err(Interrupted.into());
        }
        // Every wait below sleeps up to the deadline. A turn that starts
        // after it sends nothing, so a request is never sent with no time
        // left to read its reply.
        if !first && Instant::now() >= deadline {
            return Err(coded_retry(
                Code::Conflict,
                format!(
                    "sandbox {id} was not ready in time: it is being started, stopped, copied \
                     or removed. Try again in a moment"
                ),
            ));
        }
        first = false;
        if let Some(mut conn) =
            Conn::open(&run, CONNECT_TIMEOUT).with_context(|| format!("reaching sandbox {id}"))?
        {
            held_since = None;
            if cancelled() {
                return Err(Interrupted.into());
            }
            // A reply on its way is still read when the deadline is close:
            // the supervisor acts on a request whether or not its client
            // stays, and a caller told it failed may send it again.
            let reply_by = deadline.max(Instant::now() + CONNECT_TIMEOUT);
            let reply = match conn.request(request, reply_by) {
                Ok(reply) => reply,
                // A supervisor at the very end of a shutdown can close a
                // connection it accepted without reading it. The next look
                // finds it gone, or a new one.
                Err(e)
                    if broken < 3
                        && matches!(
                            e.kind(),
                            io::ErrorKind::UnexpectedEof
                                | io::ErrorKind::BrokenPipe
                                | io::ErrorKind::ConnectionReset
                        ) =>
                {
                    broken += 1;
                    pause_until(Duration::from_millis(20), deadline);
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    return Err(coded(
                        Code::Unavailable,
                        format!("the supervisor of sandbox {id} did not answer in time"),
                    ));
                }
                Err(e) => {
                    return Err(coded(
                        Code::Unavailable,
                        format!("talking to the supervisor of sandbox {id}: {e}"),
                    ));
                }
            };
            match parse_reply::<Value>(reply.clone()) {
                Ok(_) => return Ok(Some(Called { conn, reply })),
                Err(failure) if failure.code == Code::Conflict && failure.retry => {
                    if Instant::now() >= deadline {
                        return Err(coded_retry(
                            Code::Conflict,
                            format!("sandbox {id} is still shutting down: {}", failure.message),
                        ));
                    }
                    drop(conn);
                    pause_until(Duration::from_millis(20), deadline);
                }
                Err(failure)
                    if failure.code == Code::NotSupported
                        && failure.supported.is_some()
                        && !upgraded =>
                {
                    drop(conn);
                    upgraded = true;
                    restart_for_upgrade(&paths, id, deadline)?;
                }
                Err(failure) => return Err(refused(failure)),
            }
            continue;
        }

        match Lock::try_acquire(&paths.lock()) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(gone(id)),
            Err(e) => return Err(e).with_context(|| format!("locking sandbox {id}")),
            Ok(None) => {
                // Something holds the lock and no supervisor answers: a boot
                // before its socket is up, a copy, a removal, a VM process
                // whose supervisor died, or a command of an older enclo.
                let since = *held_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= OLD_RUNNER_AFTER
                    && !paths.ctl_socket().exists()
                    && !paths.vm_state().exists()
                    && old_runner(&paths, id).is_some()
                {
                    return Err(coded(
                        Code::Conflict,
                        format!(
                            "sandbox {id} is busy with a command started by an older enclo. \
                             Wait for it to finish, or end it with `enclo stop {id}`"
                        ),
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(coded_retry(
                        Code::Conflict,
                        format!(
                            "sandbox {id} is busy: it is being started, stopped, copied or \
                             removed. Try again in a moment"
                        ),
                    ));
                }
                pause_until(pause, deadline);
                pause = (pause * 2).min(Duration::from_millis(25));
            }
            Ok(Some(held)) => {
                held_since = None;
                let Some(boot) = boot else {
                    return Ok(None);
                };
                if let Some(at) = booted_at {
                    return Err(boot_failure(&paths, id, at));
                }
                booted_at = Some(clock::now_unix_ms());
                boot(&held)?;
                // The supervisor holds the lock now, through the descriptor
                // it inherited. This copy goes.
                drop(held);
                // On Windows the supervisor takes the lock itself, and until
                // it has, the lock looks free, which the next pass would
                // take for a boot that failed.
                #[cfg(windows)]
                wait_for_takeover(&paths.lock());
            }
        }
    }
}

/// Waits, for a while at most, until someone else holds the lock: the
/// supervisor just started, which on Windows takes it itself. A supervisor
/// that never does has failed, and the caller finds that out next.
#[cfg(windows)]
fn wait_for_takeover(lock: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if Lock::is_held(lock).unwrap_or(true) {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn pause_until(pause: Duration, deadline: Instant) {
    let left = deadline.saturating_duration_since(Instant::now());
    thread::sleep(pause.min(left).max(Duration::from_millis(1)));
}

fn gone(id: &SandboxId) -> anyhow::Error {
    coded(
        Code::NotFound,
        format!("sandbox {id} does not exist. `enclo ls` lists the ones that do"),
    )
}

/// A refusal of the supervisor's as an error that keeps its code.
fn refused(failure: Failure) -> anyhow::Error {
    if failure.retry {
        coded_retry(failure.code, failure.message)
    } else {
        coded(failure.code, failure.message)
    }
}

/// The error for a boot this call started and that did not come up: what
/// the supervisor wrote in `last.json`, when that file is this boot's, and
/// the end of its log, which never quotes the guest console.
fn boot_failure(paths: &SandboxPaths, id: &SandboxId, booted_at: u64) -> anyhow::Error {
    let detail = read_last(paths)
        .filter(|last| last.started_unix_ms + 1000 >= booted_at)
        .map(|last| last.detail)
        .filter(|detail| !detail.is_empty());
    let mut message = format!("sandbox {id} did not start");
    match detail {
        Some(detail) => message.push_str(&format!(": {detail}.")),
        None => message.push('.'),
    }
    message.push_str(&exec::log_tail(&paths.shim_log()));
    coded(Code::Unavailable, message)
}

/// `last.json`, if there is one that parses.
pub fn read_last(paths: &SandboxPaths) -> Option<LastShutdown> {
    let bytes = files::read_capped(&paths.last(), 64 * 1024).ok()??;
    serde_json::from_slice(&bytes).ok()
}

/// `vm.json`, if there is one that parses.
fn read_vm_state(paths: &SandboxPaths) -> Option<VmState> {
    let bytes = files::read_capped(&paths.vm_state(), 64 * 1024).ok()??;
    serde_json::from_slice(&bytes).ok()
}

/// A supervisor that speaks another version of the control protocol: one
/// an older or newer enclo started. One with nothing running is shut down,
/// so the next boot is on this runtime. One with commands is left alone.
fn restart_for_upgrade(paths: &SandboxPaths, id: &SandboxId, deadline: Instant) -> Result<()> {
    let status = ask(paths, &Request::Status {}, Instant::now() + STATUS_PATIENCE)
        .with_context(|| format!("asking the supervisor of sandbox {id} what it runs"))?;
    let running = status["execs"].as_array().map_or(0, Vec::len);
    let version = status["shim_version"]
        .as_str()
        .unwrap_or("unknown")
        .to_owned();
    if running > 0 {
        return Err(coded(
            Code::NotSupported,
            format!(
                "sandbox {id} runs on enclo-shim {version}, which this enclo cannot talk to, \
                 and it is running {running} commands, so it was left alone. Wait for them, \
                 then stop it with `enclo stop {id}` to start it again on this version"
            ),
        ));
    }
    ask(
        paths,
        &Request::Shutdown(ShutdownRequest {
            grace_ms: 5000,
            reason: Some(Reason::Upgrade),
            if_idle: false,
        }),
        deadline.max(Instant::now() + Duration::from_secs(5) + SHUTDOWN_ALLOWANCE),
    )
    .with_context(|| format!("stopping sandbox {id} to start it on this version"))?;
    Ok(())
}

/// One request on a connection of its own, to a supervisor that must be
/// there. The reply is returned whether it is a success or not.
fn ask(paths: &SandboxPaths, request: &Request, deadline: Instant) -> Result<Value> {
    let mut conn = Conn::open(&paths.run_dir(), CONNECT_TIMEOUT)?
        .ok_or_else(|| coded(Code::Unavailable, "the supervisor is gone"))?;
    Ok(conn.request(request, deadline)?)
}

/// What a boot does under the lock: checks, clears what an earlier VM left,
/// writes the spec, and starts the supervisor, which takes the lock over.
fn boot(home: &Home, dist: &Dist, id: &SandboxId, held: &Lock) -> Result<()> {
    home.check_private()
        .map_err(|e| coded(Code::InvalidArgument, format!("{e:#}")))?;
    let meta = store::load(home, id)?;
    // enclo's own image, which a release downloads the first time.
    if meta.root_image.is_none() {
        crate::rootfs::ensure(dist, Some(crate::rootfs::BOOT_WAIT))?;
    }
    let paths = home.sandbox(id);
    exec::check_free_space(paths.dir(), exec::MIN_FREE_BYTES)
        .map_err(|e| coded(Code::InsufficientStorage, format!("{e:#}")))?;
    files::create_private_dir(&paths.run_dir())
        .or_else(|e| {
            if paths.run_dir().is_dir() {
                Ok(())
            } else {
                Err(e)
            }
        })
        .with_context(|| format!("creating {}", paths.run_dir().display()))?;
    // Nothing holds the lock but this process, so these are left by a VM
    // that is gone, or by enclo 0.1.0.
    for stale in [
        paths.ctl_socket(),
        paths.run_dir().join("agent.sock"),
        paths.vm_state(),
        paths.runner_pid(),
    ] {
        let _ = fs::remove_file(stale);
    }
    let log = paths.shim_log();
    if log.exists() {
        let _ = fs::rename(
            &log,
            paths
                .run_dir()
                .join(format!("{}.1", enclo_ctl::files::SHIM_LOG)),
        );
    }
    let spec = write_spec(home, dist, id, &meta)?;
    spawn_supervisor(dist, &paths, &spec, held)
}

/// What the sandbox's supervisor says it is doing, or `None` when the
/// sandbox is stopped. Asked of the supervisor, so it costs a connection,
/// where [`state`] costs none.
pub fn status(home: &Home, id: &SandboxId) -> Result<Option<StatusReply>> {
    let deadline = Instant::now() + START_WAIT;
    let Some(called) = call(home, id, &Request::Status {}, Start::Never, deadline)? else {
        return Ok(None);
    };
    serde_json::from_value(called.reply)
        .map(Some)
        .with_context(|| format!("reading the status of sandbox {id}"))
}

/// The idle timeout a boot of this sandbox gets: its own, then the
/// environment's, then the default.
pub fn idle_timeout_secs(home: &Home, meta: &Meta) -> Result<u64> {
    if let Some(secs) = meta.idle_timeout_secs {
        return Ok(secs);
    }
    match std::env::var(IDLE_TIMEOUT_VAR) {
        Ok(text) if !text.is_empty() => units::parse_duration_secs(&text).map_err(|why| {
            coded(
                Code::InvalidArgument,
                format!("in {IDLE_TIMEOUT_VAR}: {why}"),
            )
        }),
        _ => Ok(crate::config::load(home)?
            .idle_timeout_secs
            .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS)),
    }
}

/// A frozen disk: writes to the sandbox's filesystem wait until it is
/// released or dropped, which thaws it.
pub struct FreezeGuard {
    conn: Option<Conn>,
}

impl FreezeGuard {
    /// Thaws the disk and says whether the freeze held to the end. False
    /// means its timeout or a shutdown thawed it first, and a copy taken
    /// meanwhile may not be consistent.
    pub fn release(mut self) -> Result<bool> {
        let mut conn = self.conn.take().expect("a guard holds its connection");
        let reply = conn
            .request(&Request::Thaw {}, Instant::now() + Duration::from_secs(30))
            .context("thawing the disk")?;
        let thawed: enclo_ctl::ThawReply = parse_reply(reply).map_err(refused)?;
        Ok(thawed.held)
    }
}

impl Drop for FreezeGuard {
    fn drop(&mut self) {
        // Closing the connection thaws the disk.
        drop(self.conn.take());
    }
}

/// Freezes the disk of a running sandbox for at most `timeout_ms`, so its
/// image can be copied consistently. `Ok(None)` means the sandbox is not
/// running. A supervisor that refuses is an error with its code.
pub fn freeze(home: &Home, id: &SandboxId, timeout_ms: u64) -> Result<Option<FreezeGuard>> {
    let request = Request::Freeze { timeout_ms };
    let deadline = Instant::now() + Duration::from_secs(10);
    Ok(
        call(home, id, &request, Start::Never, deadline)?.map(|called| FreezeGuard {
            conn: Some(called.conn),
        }),
    )
}

/// The guest's network under `policy`: a private range that exists only
/// inside the shim, which is the gateway and the resolver, and the default
/// floor. `null` for `none`, which gives the guest no network device.
///
/// `policy` must have been through [`Policy::admit`], which is where `open`
/// is refused unless the config enables it, and always for the MCP server.
/// The shim enforces whatever the spec says.
pub fn network_block(policy: Policy) -> Value {
    if policy == Policy::None {
        return Value::Null;
    }
    json!({
        "address": "10.60.0.2",
        "prefix_len": 24,
        "gateway": "10.60.0.1",
        "dns_upstream": enclo_net::dns::DEFAULT_UPSTREAMS,
        "policy": policy.as_str(),
    })
}

/// The boot spec of a sandbox, as `enclo-shim serve` reads it.
pub fn spec_of(dist: &Dist, paths: &SandboxPaths, meta: &Meta, idle_timeout_secs: u64) -> Value {
    let mut spec = json!({
        "vcpus": meta.cpus,
        "memory_mib": meta.memory_mib,
        "system_image": dist.system_image,
        "root_image": meta.root_image.as_deref().map_or_else(|| dist.root_image.clone(), std::path::PathBuf::from),
        "writable_disk": paths.disk(),
        "run_dir": paths.run_dir(),
        "network": network_block(meta.policy()),
        "boot_timeout_secs": 30,
        "serve": {
            "sandbox": meta.id,
            "execs_dir": paths.execs(),
            "lock_file": paths.lock(),
            "used_file": paths.used(),
            "idle_timeout_secs": idle_timeout_secs,
            "max_execs": 32,
            "keep_execs": exec::KEEP_EXECS,
            "kill_grace_ms": 5000,
            "min_free_bytes": exec::MIN_FREE_BYTES,
        },
    });
    // Only when there is one, so a shim from before deadlines still boots
    // a sandbox that has none.
    if let Some(at) = expires_at(paths) {
        spec["serve"]["expires_at_unix"] = json!(at);
    }
    spec
}

/// The deadline in the sandbox's `expires` file, if it has one.
pub fn expires_at(paths: &SandboxPaths) -> Option<u64> {
    let bytes = files::read_capped(&paths.expires(), 64).ok()??;
    std::str::from_utf8(&bytes).ok()?.trim().parse().ok()
}

/// Tells a running supervisor its new deadline. `Ok(false)` when there is
/// none running, or it is too old to know deadlines, and then the daemon's
/// reconciler keeps it.
pub fn send_deadline(home: &Home, id: &SandboxId, expires_at_unix: Option<u64>) -> Result<bool> {
    let request = Request::Deadline { expires_at_unix };
    match call(
        home,
        id,
        &request,
        Start::Never,
        Instant::now() + Duration::from_secs(5),
    ) {
        Ok(called) => Ok(called.is_some()),
        Err(_) => Ok(false),
    }
}

/// Writes `run/spec.json` for the next boot and returns its path.
pub fn write_spec(home: &Home, dist: &Dist, id: &SandboxId, meta: &Meta) -> Result<PathBuf> {
    let paths = home.sandbox(id);
    let spec = spec_of(dist, &paths, meta, idle_timeout_secs(home, meta)?);
    let path = paths.vm_spec();
    files::write_atomic(&path, format!("{spec:#}\n").as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Starts `enclo-shim serve --lock-fd N <spec>` in a session of its own,
/// holding the lock, with its output appended to the boot's log.
///
/// On Windows it is `enclo-shim serve <spec>`, which takes the lock itself,
/// in a process group of its own and in the sandbox's Job object, which
/// [`kill_group`] ends when the supervisor does not answer.
pub fn spawn_supervisor(
    dist: &Dist,
    paths: &SandboxPaths,
    spec: &std::path::Path,
    held: &Lock,
) -> Result<()> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(paths.shim_log())
        .with_context(|| format!("opening {}", paths.shim_log().display()))?;
    let mut command = Command::new(&dist.shim);
    command.arg("serve");
    #[cfg(unix)]
    {
        command.arg("--lock-fd");
        let fd = held.inherit_into(&mut command);
        command.arg(fd.to_string());
    }
    #[cfg(windows)]
    let _ = held;
    command
        .arg(spec)
        // Not the caller's directory: the supervisor must not keep it busy.
        // On Windows, where a working directory cannot be removed, the
        // directory of every sandbox, which nobody removes.
        .current_dir(if cfg!(windows) {
            paths.dir().parent().unwrap_or(paths.dir())
        } else {
            std::path::Path::new("/")
        });
    // A session of its own: no terminal can signal the supervisor, and it
    // does not die with the process group that started it.
    // On Windows, in the sandbox's Job object from its first instruction,
    // so whatever it starts is too, and [`kill_group`] ends them all.
    #[cfg(windows)]
    let job = Some(job_name(paths));
    #[cfg(unix)]
    let job: Option<String> = None;
    let mut child =
        enclo_sys::process::spawn_detached(&mut command, log, job.as_deref()).map_err(|e| {
            coded(
                Code::ImageNotFound,
                format!(
                    "starting {}: {e}. `enclo doctor` checks the install",
                    dist.shim.display()
                ),
            )
        })?;
    // Nobody waits for its status, which says nothing a file does not. But
    // a long-lived caller, which the MCP server is, must collect it, or it
    // stays in the process table.
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// What a sandbox's VM is doing, from its files alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    /// No VM.
    Stopped,
    /// Booting.
    Starting,
    /// Up, with this many commands running.
    Running { commands: usize },
    /// Shutting down.
    Stopping,
    /// The lock is held by something that is not a VM enclo can see: a
    /// copy, a removal, the first moment of a boot, or a command of an
    /// older enclo.
    Busy,
}

/// Reads what the sandbox's VM is doing without asking its supervisor.
pub fn state(home: &Home, id: &SandboxId) -> Result<View> {
    let paths = home.sandbox(id);
    let held = match Lock::is_held(&paths.lock()) {
        Ok(held) => held,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(gone(id)),
        Err(e) => return Err(e).with_context(|| format!("locking sandbox {id}")),
    };
    if !held {
        return Ok(View::Stopped);
    }
    Ok(match read_vm_state(&paths).map(|state| state.state) {
        Some(VmPhase::Booting) => View::Starting,
        Some(VmPhase::Running) => View::Running {
            commands: unfinished(&paths),
        },
        Some(VmPhase::Stopping) => View::Stopping,
        None => View::Busy,
    })
}

/// How many exec directories have no result yet. While a VM is up, those
/// are the ones that run: its supervisor finalised every older one when it
/// booted.
fn unfinished(paths: &SandboxPaths) -> usize {
    exec::numbers(paths)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| !paths.exec(*n).result().exists())
        .count()
}

/// How a shutdown went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stopped {
    /// False when there was no VM to stop.
    pub was_running: bool,
    /// The guest unmounted its disk, or made it read-only.
    pub clean: bool,
    /// A process had to be killed.
    pub forced: bool,
    pub detail: String,
}

impl Stopped {
    fn not_running() -> Stopped {
        Stopped {
            was_running: false,
            clean: true,
            forced: false,
            detail: String::new(),
        }
    }
}

/// Powers the sandbox's VM off. `grace_ms` is what its processes get
/// between SIGTERM and SIGKILL, and 0 kills them at once, still with the
/// disk unmounted. A sandbox that is stopped is not an error.
///
/// A supervisor that does not answer is stuck, and then its process group
/// is ended by signals, but only once a process in it is recognisably this
/// sandbox's.
pub fn shutdown(home: &Home, id: &SandboxId, grace_ms: u32, reason: Reason) -> Result<Stopped> {
    shutdown_with(home, id, grace_ms, reason, false)
}

/// [`shutdown`] only when the sandbox runs no command. The supervisor
/// decides, under the lock that admits commands, and refuses with
/// `conflict` when one runs. A supervisor that does not answer is ended
/// as [`shutdown`] ends it.
pub fn shutdown_if_idle(
    home: &Home,
    id: &SandboxId,
    grace_ms: u32,
    reason: Reason,
) -> Result<Stopped> {
    shutdown_with(home, id, grace_ms, reason, true)
}

fn shutdown_with(
    home: &Home,
    id: &SandboxId,
    grace_ms: u32,
    reason: Reason,
    if_idle: bool,
) -> Result<Stopped> {
    let paths = home.sandbox(id);
    if !paths.dir().is_dir() {
        return Err(gone(id));
    }
    let started_ms = clock::now_unix_ms();
    // A boot that has the lock and has not bound its socket yet takes a
    // moment, and so does a listing that looks at the lock.
    let look_until = Instant::now() + Duration::from_secs(2);
    let mut conn = loop {
        match Lock::acquire_within(&paths.lock(), lock::PATIENCE) {
            Ok(Some(_free)) => return Ok(Stopped::not_running()),
            Ok(None) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(gone(id)),
            Err(e) => return Err(e).with_context(|| format!("locking sandbox {id}")),
        }
        if let Some(conn) = Conn::open(&paths.run_dir(), CONNECT_TIMEOUT)? {
            break Some(conn);
        }
        if Instant::now() >= look_until {
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };

    // A supervisor that answers `status` can be asked to shut down. One
    // that does not, stopped or deadlocked, never would.
    let answers = conn.as_mut().is_some_and(|conn| {
        conn.request(&Request::Status {}, Instant::now() + STATUS_PATIENCE)
            .is_ok()
    });
    drop(conn);
    if answers {
        let request = Request::Shutdown(ShutdownRequest {
            grace_ms,
            reason: Some(reason),
            if_idle,
        });
        let patience = Duration::from_millis(u64::from(grace_ms)) + SHUTDOWN_ALLOWANCE;
        if let Ok(reply) = ask(&paths, &request, Instant::now() + patience) {
            match parse_reply::<ShutdownReply>(reply) {
                Ok(reply) => {
                    // The reply comes as the last thing the supervisor does.
                    // Wait for it to be gone, so a removal right after finds
                    // the lock free.
                    let _ = Lock::acquire_within(&paths.lock(), KILL_WAIT);
                    return Ok(Stopped {
                        was_running: true,
                        clean: reply.clean,
                        forced: reply.forced,
                        detail: reply.detail,
                    });
                }
                Err(failure) if !failure.retry => return Err(refused(failure)),
                Err(_) => {}
            }
        }
        // Gone in the middle, or at the very end: its last.json says how.
        if let Ok(Some(_free)) = Lock::acquire_within(&paths.lock(), KILL_WAIT) {
            return Ok(ended_by_itself(&paths, started_ms));
        }
    }
    kill_group(&paths, id, started_ms)
}

/// How a VM that went down while this process was asking it to ended, from
/// its last.json when that is about this shutdown.
fn ended_by_itself(paths: &SandboxPaths, since_ms: u64) -> Stopped {
    match read_last(paths).filter(|last| last.ended_unix_ms + 1000 >= since_ms) {
        Some(last) => Stopped {
            was_running: true,
            clean: last.clean,
            forced: last.forced,
            detail: last.detail,
        },
        None => Stopped {
            was_running: true,
            clean: false,
            forced: false,
            detail: "the VM went down without saying how".to_owned(),
        },
    }
}

/// The process group of the processes that hold the lock, from `vm.json`,
/// or from a 0.1.0 `runner.pid`.
#[cfg(unix)]
fn holder_group(paths: &SandboxPaths) -> Option<i32> {
    if let Some(state) = read_vm_state(paths) {
        let group = state.pgid as i32;
        if group > 1 {
            return Some(group);
        }
    }
    old_runner_pid(paths)
}

/// The process id in a 0.1.0 `runner.pid`, which is also its group's.
fn old_runner_pid(paths: &SandboxPaths) -> Option<i32> {
    let bytes = files::read_capped(&paths.runner_pid(), 64).ok()??;
    let text = String::from_utf8(bytes).ok()?;
    let pid = text.split_whitespace().next()?.parse::<i32>().ok()?;
    (pid > 1).then_some(pid)
}

/// The group of a 0.1.0 runner that still runs a command of this sandbox.
fn old_runner(paths: &SandboxPaths, id: &SandboxId) -> Option<i32> {
    old_runner_pid(paths).filter(|&group| group_is_ours(group, paths, id))
}

/// Ends the processes that hold the sandbox's lock with SIGTERM, then
/// SIGKILL, once one of them is recognisably this sandbox's. A group that
/// is not is left alone, and the error says what holds the lock.
#[cfg(unix)]
fn kill_group(paths: &SandboxPaths, id: &SandboxId, started_ms: u64) -> Result<Stopped> {
    let Some(group) = holder_group(paths).filter(|&group| group_is_ours(group, paths, id)) else {
        // Maybe it went down by itself in the meantime.
        if let Ok(Some(_free)) = Lock::acquire_within(&paths.lock(), lock::PATIENCE) {
            return Ok(ended_by_itself(paths, started_ms));
        }
        return Err(coded(
            Code::Conflict,
            format!(
                "sandbox {id} is in use, but not by a VM or a command that enclo can find the \
                 processes of, so nothing was stopped. If it is being copied or removed, try \
                 again in a moment"
            ),
        ));
    };
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        // SAFETY: killpg takes no pointers. A group that is gone already
        // gives ESRCH, which the lock wait settles.
        unsafe { libc::killpg(group, signal) };
        if signal == libc::SIGTERM {
            // A supervisor stopped with SIGSTOP takes its SIGTERM once it
            // runs again, and then shuts the VM down in order, with the
            // disk unmounted. One that is deadlocked does not, and gets
            // the SIGKILL.
            // SAFETY: as above.
            unsafe { libc::killpg(group, libc::SIGCONT) };
        }
        if let Ok(Some(_free)) = Lock::acquire_within(&paths.lock(), KILL_WAIT) {
            let _ = fs::remove_file(paths.runner_pid());
            // A supervisor that took the SIGTERM shut the VM down in order
            // and wrote how. After a SIGKILL nothing did.
            let told = read_last(paths)
                .filter(|last| signal == libc::SIGTERM && last.ended_unix_ms + 1000 >= started_ms);
            let name = if signal == libc::SIGTERM {
                "SIGTERM"
            } else {
                "SIGKILL"
            };
            return Ok(Stopped {
                was_running: true,
                clean: told.as_ref().is_some_and(|last| last.clean),
                forced: true,
                detail: format!(
                    "its supervisor did not answer, so its processes were ended with {name}"
                ),
            });
        }
    }
    Err(coded(
        Code::Unavailable,
        format!(
            "sandbox {id} is still running {}s after its processes were killed",
            2 * KILL_WAIT.as_secs()
        ),
    ))
}

/// Shuts every sandbox of the home down that has a VM, side by side.
/// Needs nothing but the home: not the dist, so it works after the runtime
/// is gone.
pub fn stop_all(home: &Home, grace_ms: u32) -> Vec<(SandboxId, Result<Stopped>)> {
    let Ok(entries) = fs::read_dir(home.sandboxes()) else {
        return Vec::new();
    };
    let mut ids: Vec<SandboxId> = entries
        .flatten()
        .filter_map(|entry| SandboxId::parse(entry.file_name().to_str()?).ok())
        .filter(|id| Lock::is_held(&home.sandbox(id).lock()).unwrap_or(false))
        .collect();
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let threads: Vec<_> = ids
        .into_iter()
        .map(|id| {
            let home = home.clone();
            thread::spawn(move || {
                let outcome = shutdown(&home, &id, grace_ms, Reason::Stop);
                (id, outcome)
            })
        })
        .collect();
    threads
        .into_iter()
        .filter_map(|thread| thread.join().ok())
        .collect()
}

/// Whether some process in group `group` is this sandbox's: its supervisor
/// or VM process, which were started with its `run/spec.json`, or a runner,
/// shim or VM process of enclo 0.1.0, which name the sandbox or a spec in
/// its exec directories.
///
/// A process group number alone proves nothing. A file that names one can
/// be left by processes that were killed, and the number can come to mean
/// another group. A group cannot take the number of one that still has
/// members, so one member that is recognisably ours settles whose it is.
fn group_is_ours(group: i32, paths: &SandboxPaths, id: &SandboxId) -> bool {
    let dir = paths.dir().display().to_string();
    group_commands(group)
        .iter()
        .any(|command| is_ours(command, id.as_str(), &dir))
}

/// The test of one command line. `dir` is the sandbox's directory.
fn is_ours(command: &str, id: &str, dir: &str) -> bool {
    let command = command.trim_end();
    if command.ends_with(&format!("{dir}/run/spec.json")) {
        return true;
    }
    // The runner of 0.1.0: `enclo _exec <id> <n> <fd>`.
    if format!("{command} ").contains(&format!(" _exec {id} ")) {
        return true;
    }
    // Its shim and VM process: `enclo-shim run|vm <dir>/execs/<n>/spec.json`.
    let execs = format!("{dir}/execs/");
    command
        .rsplit_once(&execs)
        .and_then(|(_, rest)| rest.strip_suffix("/spec.json"))
        .is_some_and(|number| exec::parse_number(number).is_some())
}

/// The command lines of the processes in process group `group`.
#[cfg(target_os = "linux")]
fn group_commands(group: i32) -> Vec<String> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut commands = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        // The process group is the third field after the name, and the name
        // is in parentheses and may itself hold spaces and parentheses.
        let Ok(stat) = fs::read_to_string(dir.join("stat")) else {
            continue;
        };
        let after_name = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
        if after_name.split_whitespace().nth(2) != Some(&group.to_string()) {
            continue;
        }
        if let Ok(raw) = fs::read(dir.join("cmdline")) {
            let words: Vec<String> = raw
                .split(|&byte| byte == 0)
                .map(|word| String::from_utf8_lossy(word).into_owned())
                .collect();
            commands.push(words.join(" "));
        }
    }
    commands
}

/// No process groups on Windows: the sandbox's Job object stands in for
/// one, and is the sandbox's by its name. See [`kill_group`].
#[cfg(windows)]
fn group_commands(_group: i32) -> Vec<String> {
    Vec::new()
}

/// The name of a sandbox's Job object: its directory's, hashed, so two
/// homes never share one.
#[cfg(windows)]
fn job_name(paths: &SandboxPaths) -> String {
    // FNV-1a, which is stable across builds, unlike std's hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in paths.dir().to_string_lossy().to_lowercase().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("enclo-sandbox-{hash:016x}")
}

/// Ends the processes that hold the sandbox's lock: its Job object, and
/// when there is none, which is when the daemon that started it ran in
/// another login session, the supervisor and the VM process `vm.json`
/// names, once each is shown to run `enclo-shim`. Windows has no SIGTERM to
/// try first: the supervisor was asked to shut down already, and did not
/// answer.
#[cfg(windows)]
fn kill_group(paths: &SandboxPaths, id: &SandboxId, started_ms: u64) -> Result<Stopped> {
    const KILLED: u32 = 128 + 9;
    let mut ended = enclo_sys::process::job::terminate(&job_name(paths), KILLED).unwrap_or(false);
    if !ended && let Some(state) = read_vm_state(paths) {
        // Both were started with this sandbox's spec on their command
        // line. Checked and ended through one handle, so a process id that
        // has passed to another process is never ended for this sandbox.
        let spec = paths.vm_spec().display().to_string();
        for pid in [Some(state.pid), state.vm_pid].into_iter().flatten() {
            let Ok(process) = enclo_sys::process::Process::open(pid) else {
                continue;
            };
            let ours = process
                .command_line()
                .is_ok_and(|line| line.contains(&spec));
            if ours && process.terminate(KILLED).is_ok() {
                ended = true;
            }
        }
    }
    if let Ok(Some(_free)) = Lock::acquire_within(&paths.lock(), KILL_WAIT) {
        if !ended {
            return Ok(ended_by_itself(paths, started_ms));
        }
        return Ok(Stopped {
            was_running: true,
            clean: false,
            forced: true,
            detail: "its supervisor did not answer, so its processes were ended".to_owned(),
        });
    }
    Err(coded(
        Code::Conflict,
        format!(
            "sandbox {id} is in use, but not by a VM or a command that enclo can find the \
             processes of, so nothing was stopped. If it is being copied or removed, try \
             again in a moment"
        ),
    ))
}

/// The command lines of the processes in process group `group`.
#[cfg(all(unix, not(target_os = "linux")))]
fn group_commands(group: i32) -> Vec<String> {
    // No /proc here. `ps` prints the group and the whole command line of
    // every process, and an `=` after a column name leaves out its header.
    let Ok(output) = Command::new("ps")
        .args(["-A", "-o", "pgid=", "-o", "command="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (pgid, command) = line.trim_start().split_once(char::is_whitespace)?;
            (pgid.parse() == Ok(group)).then(|| command.trim_start().to_owned())
        })
        .collect()
}

// The tests stand in for supervisors with shell scripts and process
// groups, which Windows does not have.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testing::{Answer, Script, StandIn, TempDir};
    use enclo_ctl::Envelope;
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn id() -> SandboxId {
        SandboxId::parse("sb_abcdefgh").unwrap()
    }

    /// A sandbox directory made by hand, with no disk worth booting.
    fn sandbox(name: &str) -> (TempDir, Home, SandboxPaths) {
        let tmp = TempDir::new(name);
        let home = Home::at(tmp.path());
        let paths = home.sandbox(&id());
        fs::create_dir_all(paths.execs()).unwrap();
        fs::create_dir_all(paths.run_dir()).unwrap();
        fs::write(paths.lock(), b"").unwrap();
        (tmp, home, paths)
    }

    fn exec_request() -> Request {
        Request::Exec(enclo_ctl::ExecRequest {
            commands: vec![enclo_ctl::Command {
                argv: vec!["true".to_owned()],
                env: Vec::new(),
                cwd: "/root".to_owned(),
                user: String::new(),
                timeout_secs: 5,
            }],
            stop_on_failure: true,
            output_limit_bytes: None,
            kill_grace_ms: None,
        })
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    /// A script that says yes to everything, with exec number 7.
    fn agreeable() -> Script {
        Arc::new(|request: &Value| match request["op"].as_str() {
            Some("exec") => Answer::reply(json!({"ok": true, "exec": 7, "boot_ms": null})),
            Some("shutdown") => {
                Answer::reply(json!({"ok": true, "clean": true, "forced": false, "detail": ""}))
                    .then_exit()
            }
            Some("status") => Answer::reply(json!({"ok": true, "execs": [], "shim_version": "x"})),
            _ => Answer::reply(json!({"ok": true})),
        })
    }

    /// A boot that starts a stand-in with `script`, handing it the lock, and
    /// counts how often it ran.
    struct Booter {
        boots: AtomicUsize,
        standins: Mutex<Vec<StandIn>>,
        run: PathBuf,
        script: Script,
    }

    impl Booter {
        fn new(paths: &SandboxPaths, script: Script) -> Booter {
            Booter {
                boots: AtomicUsize::new(0),
                standins: Mutex::new(Vec::new()),
                run: paths.run_dir(),
                script,
            }
        }

        fn boot(&self, held: &Lock) -> Result<()> {
            self.boots.fetch_add(1, Ordering::SeqCst);
            let standin = StandIn::start(
                &self.run,
                Some(held.share().unwrap()),
                Arc::clone(&self.script),
            );
            self.standins.lock().unwrap().push(standin);
            Ok(())
        }
    }

    #[test]
    fn a_supervisor_that_is_up_is_asked_and_nothing_boots() {
        let (_tmp, home, paths) = sandbox("vm-up");
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        let standin = StandIn::start(&paths.run_dir(), Some(held), agreeable());
        let boots = AtomicUsize::new(0);
        let boot = |_: &Lock| -> Result<()> {
            boots.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let called = call_with(&home, &id(), &exec_request(), Some(&boot), soon())
            .unwrap()
            .unwrap();
        assert_eq!(called.reply["exec"], 7);
        assert_eq!(boots.load(Ordering::SeqCst), 0);
        // What went over the wire is a whole request with its version.
        let seen = standin.seen.lock().unwrap()[0].clone();
        let sent: Envelope = serde_json::from_value(seen).unwrap();
        assert_eq!(sent, Envelope::new(exec_request()));
    }

    #[test]
    fn a_free_lock_makes_the_caller_the_one_starter() {
        let (_tmp, home, paths) = sandbox("vm-starter");
        let booter = Booter::new(&paths, agreeable());
        let boot = |held: &Lock| booter.boot(held);
        let called = call_with(&home, &id(), &exec_request(), Some(&boot), soon())
            .unwrap()
            .unwrap();
        assert_eq!(called.reply["exec"], 7);
        assert_eq!(booter.boots.load(Ordering::SeqCst), 1);
        // The stand-in has the lock now, as a supervisor does.
        assert!(Lock::is_held(&paths.lock()).unwrap());
    }

    #[test]
    fn eight_callers_on_a_stopped_sandbox_share_one_boot() {
        let (_tmp, home, paths) = sandbox("vm-eight");
        let booter = Booter::new(&paths, agreeable());
        thread::scope(|scope| {
            let callers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let boot = |held: &Lock| booter.boot(held);
                        call_with(&home, &id(), &exec_request(), Some(&boot), soon())
                            .map(|called| called.unwrap().reply["exec"].clone())
                    })
                })
                .collect();
            for caller in callers {
                assert_eq!(caller.join().unwrap().unwrap(), 7);
            }
        });
        assert_eq!(booter.boots.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_boot_that_fails_is_tried_once_and_told_with_its_own_words() {
        let (_tmp, home, paths) = sandbox("vm-failed");
        let boots = AtomicUsize::new(0);
        // A supervisor that died at once and left its verdict.
        let boot = |_: &Lock| -> Result<()> {
            boots.fetch_add(1, Ordering::SeqCst);
            let now = clock::now_unix_ms();
            let last = json!({
                "v": 1, "reason": "boot_failed", "clean": true, "forced": false,
                "detail": "the agent never dialled in", "started_unix_ms": now,
                "ended_unix_ms": now, "uptime_ms": 3, "boot_ms": null, "execs_total": 0,
                "net": null,
            });
            fs::write(paths.last(), last.to_string()).unwrap();
            fs::write(paths.shim_log(), "enclo-shim: the boot failed\n").unwrap();
            Ok(())
        };
        let err = call_with(&home, &id(), &exec_request(), Some(&boot), soon())
            .err()
            .unwrap();
        assert_eq!(crate::error::code_of(&err), Code::Unavailable);
        let text = format!("{err:#}");
        assert!(
            text.contains("did not start: the agent never dialled in"),
            "{text}"
        );
        assert!(text.contains("the boot failed"), "{text}");
        assert_eq!(boots.load(Ordering::SeqCst), 1);

        // A last.json from an earlier boot is not taken for this one's.
        let old = json!({
            "v": 1, "reason": "idle", "clean": true, "forced": false,
            "detail": "an old story", "started_unix_ms": 1000, "ended_unix_ms": 2000,
            "uptime_ms": 1000, "boot_ms": 140.0, "execs_total": 3, "net": null,
        });
        let quiet = |_: &Lock| -> Result<()> {
            fs::write(paths.last(), old.to_string()).unwrap();
            Ok(())
        };
        let err = call_with(&home, &id(), &exec_request(), Some(&quiet), soon())
            .err()
            .unwrap();
        assert!(!format!("{err:#}").contains("old story"), "{err:#}");
    }

    #[test]
    fn an_interrupt_before_the_request_boots_nothing_and_sends_nothing() {
        // Raised before the call: a free lock is not taken and nothing boots.
        let (_tmp, home, paths) = sandbox("vm-cancel");
        let booter = Booter::new(&paths, agreeable());
        let boot = |held: &Lock| booter.boot(held);
        let raised = AtomicBool::new(true);
        let err = call_cancellable(
            &home,
            &id(),
            &exec_request(),
            Some(&boot),
            Some(&raised),
            soon(),
        )
        .err()
        .unwrap();
        assert!(err.is::<Interrupted>(), "{err:#}");
        assert_eq!(booter.boots.load(Ordering::SeqCst), 0);

        // Raised while the sandbox is busy: the wait ends at once, long
        // before its deadline.
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        let raised = AtomicBool::new(false);
        let began = Instant::now();
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                raised.store(true, Ordering::Relaxed);
            });
            let err = call_cancellable(
                &home,
                &id(),
                &exec_request(),
                Some(&boot),
                Some(&raised),
                soon(),
            )
            .err()
            .unwrap();
            assert!(err.is::<Interrupted>(), "{err:#}");
        });
        assert!(began.elapsed() < Duration::from_secs(2));
        drop(held);
        assert_eq!(booter.boots.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_call_whose_time_ran_out_while_waiting_sends_nothing() {
        let (_tmp, home, paths) = sandbox("vm-late");
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_millis(100);
        // The supervisor comes up after the deadline. The call has given up
        // by then and must not send its exec to it.
        let late = thread::spawn({
            let run = paths.run_dir();
            move || {
                thread::sleep(Duration::from_millis(300));
                StandIn::start(&run, Some(held), agreeable())
            }
        });
        let err = call_with(&home, &id(), &exec_request(), None, deadline)
            .err()
            .unwrap();
        assert_eq!(crate::error::code_of(&err), Code::Conflict);
        assert!(crate::error::is_retry(&err));
        let standin = late.join().unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(standin.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_supervisor_that_is_stopping_is_waited_out() {
        let (_tmp, home, paths) = sandbox("vm-stopping");
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        let refusals = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&refusals);
        let script: Script = Arc::new(move |_: &Value| {
            if counted.fetch_add(1, Ordering::SeqCst) < 3 {
                Answer::reply(json!({
                    "ok": false, "code": "conflict", "message": "the sandbox is shutting down",
                    "retry": true,
                }))
            } else {
                Answer::reply(json!({"ok": true, "exec": 2, "boot_ms": null}))
            }
        });
        let _standin = StandIn::start(&paths.run_dir(), Some(held), script);
        let called = call_with(&home, &id(), &exec_request(), None, soon())
            .unwrap()
            .unwrap();
        assert_eq!(called.reply["exec"], 2);
        assert_eq!(refusals.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn never_means_a_stopped_sandbox_is_not_running() {
        let (_tmp, home, _paths) = sandbox("vm-never");
        assert!(
            call_with(&home, &id(), &exec_request(), None, soon())
                .unwrap()
                .is_none()
        );
        // And a sandbox that is not there at all says so.
        let other = SandboxId::parse("sb_zzzzzzzz").unwrap();
        let err = call_with(&home, &other, &exec_request(), None, soon())
            .err()
            .unwrap();
        assert_eq!(crate::error::code_of(&err), Code::NotFound);
    }

    /// A supervisor of another version: it refuses every request but
    /// `status` and `shutdown`, and lists `execs` running.
    fn other_version(execs: usize) -> Script {
        Arc::new(move |request: &Value| match request["op"].as_str() {
            Some("status") => Answer::reply(json!({
                "ok": true, "shim_version": "9.9.9",
                "execs": (0..execs).map(|n| json!({"exec": n + 1})).collect::<Vec<_>>(),
            })),
            Some("shutdown") => {
                Answer::reply(json!({"ok": true, "clean": true, "forced": false, "detail": ""}))
                    .then_exit()
            }
            _ => Answer::reply(json!({
                "ok": false, "code": "not_supported", "message": "version 2 only",
                "supported": [2, 2],
            })),
        })
    }

    #[test]
    fn an_idle_supervisor_of_another_version_is_restarted_and_a_busy_one_left() {
        let (_tmp, home, paths) = sandbox("vm-upgrade");
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        let old = StandIn::start(&paths.run_dir(), Some(held), other_version(0));
        let booter = Booter::new(&paths, agreeable());
        let boot = |held: &Lock| booter.boot(held);
        let called = call_with(&home, &id(), &exec_request(), Some(&boot), soon())
            .unwrap()
            .unwrap();
        assert_eq!(called.reply["exec"], 7);
        assert_eq!(old.ops(), ["exec", "status", "shutdown"]);
        assert_eq!(
            old.seen.lock().unwrap()[2]["reason"],
            "upgrade",
            "the shutdown says why"
        );
        assert_eq!(booter.boots.load(Ordering::SeqCst), 1);
        drop(old);

        let (_tmp, home, paths) = sandbox("vm-upgrade-busy");
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        let busy = StandIn::start(&paths.run_dir(), Some(held), other_version(2));
        let err = call_with(&home, &id(), &exec_request(), Some(&boot), soon())
            .err()
            .unwrap();
        assert_eq!(crate::error::code_of(&err), Code::NotSupported);
        let text = format!("{err:#}");
        assert!(
            text.contains("enclo-shim 9.9.9") && text.contains("2 commands"),
            "{text}"
        );
        assert_eq!(busy.ops(), ["exec", "status"]);
    }

    /// A stand-in for a runner of enclo 0.1.0: a process that leads its own
    /// group, holds the lock, and has the runner's words on its command
    /// line. The words after the script are `$0` and the arguments, which
    /// the script ignores.
    fn old_runner_process(held: &Lock) -> std::process::Child {
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 30; true", "enclo", "_exec"])
            .args([id().as_str(), "1", "9"])
            .process_group(0);
        held.inherit_into(&mut command);
        command.spawn().unwrap()
    }

    #[test]
    fn a_command_of_enclo_0_1_0_holding_the_lock_is_a_conflict() {
        let (_tmp, home, paths) = sandbox("vm-old-runner");
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        let mut child = old_runner_process(&held);
        drop(held);
        fs::write(paths.runner_pid(), format!("{} 1\n", child.id())).unwrap();
        let started = Instant::now();
        let err = call_with(&home, &id(), &exec_request(), None, soon())
            .err()
            .unwrap();
        assert!(started.elapsed() >= OLD_RUNNER_AFTER);
        assert!(started.elapsed() < Duration::from_secs(8));
        assert_eq!(crate::error::code_of(&err), Code::Conflict);
        assert!(format!("{err}").contains("older enclo"), "{err}");

        // `stop` ends it, by its group.
        let stopped = shutdown(&home, &id(), 0, Reason::Stop).unwrap();
        assert!(stopped.was_running && stopped.forced, "{stopped:?}");
        assert!(!child.wait().unwrap().success());
        assert!(!paths.runner_pid().exists());
        assert!(!Lock::is_held(&paths.lock()).unwrap());
    }

    #[test]
    fn the_group_kill_never_kills_a_group_it_cannot_recognise() {
        let (_tmp, home, paths) = sandbox("vm-stranger");
        // A process that has nothing to do with enclo, in a group of its
        // own. A stale file names it, as it would after the number of a
        // killed supervisor came round again.
        let mut stranger = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        fs::write(paths.runner_pid(), format!("{} 1\n", stranger.id())).unwrap();
        let state = json!({
            "v": 1, "state": "running", "pid": stranger.id(), "vm_pid": null,
            "pgid": stranger.id(), "started_unix_ms": 1, "ready_unix_ms": 2, "boot_ms": 1.0,
            "shim_version": "0.1.0", "agent_version": null, "ctl_protocol": 1,
            "idle_timeout_secs": 900, "spec": "/elsewhere/spec.json",
        });
        fs::write(paths.vm_state(), state.to_string()).unwrap();
        // The lock is held by something that is not a VM: a listing, a
        // removal, a copy of the disk.
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();

        let err = shutdown(&home, &id(), 0, Reason::Stop).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::Conflict);
        assert!(format!("{err}").contains("nothing was stopped"), "{err}");
        // SAFETY: signal 0 sends nothing. It asks whether the process is there.
        assert_eq!(unsafe { libc::kill(stranger.id() as i32, 0) }, 0);
        assert!(stranger.try_wait().unwrap().is_none(), "it was killed");

        // With the lock free there is nothing to stop.
        drop(held);
        let stopped = shutdown(&home, &id(), 0, Reason::Stop).unwrap();
        assert!(!stopped.was_running);
        assert!(stranger.try_wait().unwrap().is_none(), "it was killed");
        stranger.kill().unwrap();
        stranger.wait().unwrap();
    }

    #[test]
    fn a_group_is_ours_by_the_spec_of_its_supervisor_or_by_an_old_runner() {
        let dir = "/h/sandboxes/sb_abcdefgh";
        let id = "sb_abcdefgh";
        for ours in [
            "/h/dist/current/enclo-shim serve --lock-fd 5 /h/sandboxes/sb_abcdefgh/run/spec.json",
            "/h/dist/current/enclo-shim vm /h/sandboxes/sb_abcdefgh/run/spec.json ",
            "/h/bin/enclo _exec sb_abcdefgh 3 5",
            "/h/dist/current/enclo-shim run /h/sandboxes/sb_abcdefgh/execs/3/spec.json",
            "/h/dist/current/enclo-shim vm /h/sandboxes/sb_abcdefgh/execs/12/spec.json",
        ] {
            assert!(is_ours(ours, id, dir), "{ours}");
        }
        for other in [
            "sleep 300",
            "/h/bin/enclo _exec sb_abcdefgj 3 5",
            "/h/bin/enclo exec sb_abcdefgh true",
            "enclo-shim serve /h/sandboxes/sb_abcdefgj/run/spec.json",
            "cat /h/sandboxes/sb_abcdefgh/run/spec.json.bak",
            "enclo-shim run /h/sandboxes/sb_abcdefgh/execs/../spec.json",
            "enclo-shim run /h/sandboxes/sb_abcdefgh/execs/0/spec.json",
            "",
        ] {
            assert!(!is_ours(other, id, dir), "{other}");
        }
        // And the real thing: this test process is in some group, and that
        // group's command lines can be read.
        // SAFETY: getpgrp takes no arguments and cannot fail.
        let mine = unsafe { libc::getpgrp() };
        assert!(!group_commands(mine).is_empty());
        assert!(!group_is_ours(
            mine,
            &SandboxPaths::at(dir),
            &SandboxId::parse(id).unwrap()
        ));
    }

    #[test]
    fn the_state_is_read_from_the_lock_and_vm_json() {
        let (_tmp, home, paths) = sandbox("vm-state");
        assert_eq!(state(&home, &id()).unwrap(), View::Stopped);
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        assert_eq!(state(&home, &id()).unwrap(), View::Busy);
        let write = |phase: &str| {
            let state = json!({
                "v": 1, "state": phase, "pid": 1, "vm_pid": null, "pgid": 1,
                "started_unix_ms": 1, "ready_unix_ms": null, "boot_ms": null,
                "shim_version": "0.2.0", "agent_version": null, "ctl_protocol": 1,
                "idle_timeout_secs": 900, "spec": "x",
            });
            fs::write(paths.vm_state(), state.to_string()).unwrap();
        };
        write("booting");
        assert_eq!(state(&home, &id()).unwrap(), View::Starting);
        write("running");
        assert_eq!(state(&home, &id()).unwrap(), View::Running { commands: 0 });
        for n in [3, 4] {
            fs::create_dir_all(paths.exec(n).dir()).unwrap();
        }
        fs::write(paths.exec(3).result(), b"{}").unwrap();
        assert_eq!(state(&home, &id()).unwrap(), View::Running { commands: 1 });
        write("stopping");
        assert_eq!(state(&home, &id()).unwrap(), View::Stopping);
        // A vm.json left by a VM that is gone says nothing.
        drop(held);
        assert_eq!(state(&home, &id()).unwrap(), View::Stopped);
    }

    #[test]
    fn shutdown_asks_the_supervisor_and_waits_for_it_to_go() {
        let (_tmp, home, paths) = sandbox("vm-shutdown");
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        let script: Script = Arc::new(|request: &Value| match request["op"].as_str() {
            Some("shutdown") => Answer::reply(json!({
                "ok": true, "clean": false, "forced": true, "detail": "a busy loop device",
            }))
            .then_exit(),
            _ => Answer::reply(json!({"ok": true, "execs": []})),
        });
        let mut standin = StandIn::start(&paths.run_dir(), Some(held), script);
        let stopped = shutdown(&home, &id(), 1500, Reason::Stop).unwrap();
        assert_eq!(
            stopped,
            Stopped {
                was_running: true,
                clean: false,
                forced: true,
                detail: "a busy loop device".to_owned()
            }
        );
        assert_eq!(standin.ops(), ["status", "shutdown"]);
        assert_eq!(standin.seen.lock().unwrap()[1]["grace_ms"], 1500);
        assert_eq!(standin.seen.lock().unwrap()[1]["reason"], "stop");
        standin.wait_gone();
        assert!(!Lock::is_held(&paths.lock()).unwrap());
        // Stopped already: not an error, and nothing to say.
        assert!(!shutdown(&home, &id(), 0, Reason::Stop).unwrap().was_running);
    }

    #[test]
    fn the_spec_names_the_disks_the_sandbox_and_the_idle_timeout() {
        let home = Home::at("/h");
        let paths = home.sandbox(&id());
        let dist = Dist::in_dir(std::path::Path::new("/d"));
        let mut meta = Meta {
            id: id().to_string(),
            created: "2026-11-27T16:40:02Z".to_owned(),
            cpus: 4,
            memory_mib: 512,
            network: true,
            policy: None,
            image: None,
            root_image: None,
            image_env: Vec::new(),
            forked_from: None,
            label: None,
            idle_timeout_secs: Some(3),
            name: None,
        };
        let spec = spec_of(
            &dist,
            &paths,
            &meta,
            idle_timeout_secs(&home, &meta).unwrap(),
        );
        assert_eq!(spec["vcpus"], 4);
        assert_eq!(spec["memory_mib"], 512);
        assert_eq!(spec["system_image"], "/d/system.erofs");
        assert_eq!(spec["root_image"], "/d/rootfs.erofs");
        assert_eq!(spec["writable_disk"], "/h/sandboxes/sb_abcdefgh/disk.ext4");
        assert_eq!(spec["run_dir"], "/h/sandboxes/sb_abcdefgh/run");
        assert_eq!(spec["network"]["policy"], "public");
        assert_eq!(
            spec["network"]["dns_upstream"],
            json!(["1.1.1.1", "9.9.9.9"])
        );
        assert!(spec["network"].get("floor").is_none());
        assert!(spec.get("exec").is_none());
        let serve = &spec["serve"];
        assert_eq!(serve["sandbox"], "sb_abcdefgh");
        assert_eq!(serve["execs_dir"], "/h/sandboxes/sb_abcdefgh/execs");
        assert_eq!(serve["lock_file"], "/h/sandboxes/sb_abcdefgh/lock");
        assert_eq!(serve["used_file"], "/h/sandboxes/sb_abcdefgh/used");
        assert_eq!(serve["idle_timeout_secs"], 3);
        assert_eq!(serve["keep_execs"], 20);
        assert_eq!(serve["min_free_bytes"], 64 << 20);

        meta.network = true;
        meta.policy = Some("open".to_owned());
        let spec = spec_of(&dist, &paths, &meta, 3);
        assert_eq!(spec["network"]["policy"], "open");

        // A policy that disagrees with `network`, as a hand-edited or a
        // future meta.json might have, is never wider than `public`.
        meta.network = true;
        meta.policy = Some("none".to_owned());
        assert_eq!(meta.policy(), Policy::Public);
        meta.policy = Some("lan".to_owned());
        assert_eq!(meta.policy(), Policy::Public);

        meta.network = false;
        meta.policy = None;
        meta.idle_timeout_secs = Some(0);
        let spec = spec_of(
            &dist,
            &paths,
            &meta,
            idle_timeout_secs(&home, &meta).unwrap(),
        );
        assert!(spec["network"].is_null());
        assert_eq!(spec["serve"]["idle_timeout_secs"], 0);
    }
}
