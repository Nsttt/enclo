//! The agent's one session: connect, get configured, serve the shim until
//! it says to power off or goes away, and leave the disk unmounted.
//!
//! The thread that runs [`session`] is the only one that reads the
//! connection, and it never waits for a command, a pipe or a mount. It
//! starts commands, passes signals, stdin and credit to them, and hands a
//! freeze to a thread of its own. The one thing it does at length is the
//! shutdown, and nothing else is worth reading by then.
//!
//! Every way out that comes after the first mount goes through [`teardown`]:
//! a power-off, the shim hanging up, a connection that breaks in either
//! direction, and a boot that fails halfway. A guest that stopped with its
//! disk mounted would cost the sandbox its latest writes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use enclo_proto::{
    AGENT_PORT, Body, Bye, Configure, Error as ProtoError, Frame, FsState, Hello, Network,
    PROTOCOL_VERSION, Ready, RootMount, capability, read_frame,
};

use crate::exec::{self, Wire};
use crate::flow::Link;
use crate::mounts::{self, Tried};
use crate::reaper;
use crate::sys;
use crate::table::{self, Table};
use crate::user;

/// Where the agent assembles the workload root. `/run` is a tmpfs, because
/// the system image the agent boots from is read-only.
const RUN_DIR: &str = "/run";
const LOWER_DIR: &str = "/run/enclo/lower";
const RW_DIR: &str = "/run/enclo/rw";
const UPPER_DIR: &str = "/run/enclo/rw/upper";
const WORK_DIR: &str = "/run/enclo/rw/work";
pub const ROOT_DIR: &str = "/run/enclo/root";
/// The bind mount that pins the workload's mount namespace, whose root is
/// `ROOT_DIR`. Commands, the boot hook and the file helpers join it.
pub const WORKLOAD_NS: &str = "/run/enclo/workload.ns";

/// Set once the workload's namespace is pinned. Without it, commands
/// enter `ROOT_DIR` with chroot, as they did before there was one.
pub static NAMESPACED: AtomicBool = AtomicBool::new(false);

/// Kernel filesystems the workload expects, bound from the agent's own mounts.
const BOUND: [&str; 3] = ["dev", "proc", "sys"];

/// Directories of the image that are kept on the writable disk itself, by
/// the name of their directory on it, and bound into the root instead of
/// sitting in the overlay. Docker stacks overlays of its own in
/// `/var/lib/docker`, and the kernel refuses an overlay whose upper
/// directory is on another overlay. Only an image that has the directory
/// gets it.
const ON_DISK: [(&str, &str); 1] = [("var/lib/docker", "docker")];

/// What an image runs at every boot, as root and in the background, such
/// as the service that starts Docker. Its output goes to `BOOT_LOG`. Both
/// are paths in the workload root.
const BOOT_HOOK: &str = "/etc/enclo/boot";
const BOOT_LOG: &str = "var/log/enclo-boot.log";

/// What the writable disk is mounted with when it is ext4. An error makes
/// it read-only, which a command sees as failed writes, where the default
/// would go on writing to a filesystem known to be damaged. The inode
/// tables of a fresh disk are not zeroed in the background, which on a
/// sparse 64 GiB image would write for minutes into every first boot.
const EXT4_OPTIONS: &str = "errors=remount-ro,noinit_itable";

/// How long the agent waits for the shim to hang up after saying bye, and
/// for the connection's writer to come free to say it.
const BYE_WAIT: Duration = Duration::from_secs(2);
/// The grace processes get when the shim is gone and nobody named one.
const ORPHANED_GRACE_MS: u32 = 2000;
/// How long processes get to die of SIGKILL.
const KILL_WAIT: Duration = Duration::from_secs(5);
/// How long the commands' last frames get to go out before the bye.
const EXIT_WAIT: Duration = Duration::from_millis(500);
/// How long an unmount is tried again while the kernel says busy. A process
/// that is gone can leave its last open file to be closed a moment later.
const UNMOUNT_WAIT: Duration = Duration::from_secs(1);
/// How often the mounts inside the workload root are listed and detached.
const DETACH_PASSES: usize = 3;

/// Set once the first mount is made. From then on every way out unmounts.
static MOUNTED: AtomicBool = AtomicBool::new(false);
/// The device of the writable disk, set just before it is mounted. The
/// shutdown asks it whether a filesystem still holds it.
static UPPER_DEVICE: OnceLock<String> = OnceLock::new();

/// Entry point. Whatever happens, the guest stops when this is done, because
/// PID 1 must never return.
pub fn run() -> ! {
    let agent_start = sys::boot_ns();
    prepare();
    if let Err(e) = session(agent_start) {
        eprintln!("enclo-agent: fatal: {e}");
    }
    sys::stop_guest()
}

/// What any init does first. The kernel starts the agent straight from
/// the system image, with only `/dev` mounted, so the agent mounts the
/// rest of what a Linux system expects and brings up loopback. Each step
/// that fails is reported and the boot goes on: a guest without one of
/// them still serves most commands, and the shim hears why the rest fail.
fn prepare() {
    let quiet = libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID | libc::MS_RELATIME;
    let mounts: [(&str, &str, &str, libc::c_ulong); 6] = [
        // The kernel mounted this one already, and says EBUSY.
        ("devtmpfs", "/dev", "devtmpfs", libc::MS_RELATIME),
        ("proc", "/proc", "proc", quiet),
        ("sysfs", "/sys", "sysfs", quiet),
        ("cgroup2", "/sys/fs/cgroup", "cgroup2", quiet),
        (
            "devpts",
            "/dev/pts",
            "devpts",
            libc::MS_NOEXEC | libc::MS_NOSUID | libc::MS_RELATIME,
        ),
        (
            "tmpfs",
            "/dev/shm",
            "tmpfs",
            libc::MS_NOEXEC | libc::MS_NOSUID | libc::MS_RELATIME,
        ),
    ];
    for (source, target, fstype, flags) in mounts {
        // The first three are in the system image, which is read-only. The
        // others are on filesystems mounted here.
        let _ = fs::create_dir(target);
        match sys::mount(source, target, Some(fstype), flags, None) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {}
            Err(e) => eprintln!("enclo-agent: mounting {target}: {e}"),
        }
    }
    let _ = std::os::unix::fs::symlink("/proc/self/fd", "/dev/fd");
    if let Err(e) = sys::link_up("lo") {
        eprintln!("enclo-agent: {e}");
    }
}

fn connect() -> io::Result<File> {
    // The shim listens before it boots the guest, so one attempt normally
    // succeeds. The retries cover a device that is still settling.
    let mut last = None;
    for _ in 0..50 {
        match sys::connect_vsock(AGENT_PORT) {
            Ok(fd) => return Ok(File::from(fd)),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(last.expect("at least one attempt was made"))
}

/// Sends a frame on the control stream, as an error when it did not go out.
fn send(link: &Wire, body: Body) -> io::Result<()> {
    if link.send(&Frame::control(body)) {
        Ok(())
    } else {
        Err(io::Error::other("the connection to the shim is broken"))
    }
}

fn session(agent_start: u64) -> io::Result<()> {
    let mut reader = connect()?;
    // A write that fails closes the socket for the reader too. The reader
    // is the one thread that runs the shutdown, and this is how a writer
    // tells it the connection is gone.
    let socket = reader.as_raw_fd();
    let link: Arc<Wire> = Arc::new(Link::new(reader.try_clone()?, move || {
        sys::shutdown_socket(socket)
    }));

    send(
        &link,
        Body::Hello(Hello {
            protocol: PROTOCOL_VERSION,
            capabilities: [
                capability::EXEC,
                capability::EXEC_MULTI,
                capability::EXEC_SIGNAL,
                capability::EXEC_STDIN,
                capability::POWEROFF_GRACE,
                capability::FS_FREEZE,
                capability::CLOCK,
                capability::FS_TAR,
                capability::EXEC_USER,
            ]
            .map(str::to_owned)
            .to_vec(),
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            agent_start_boot_ns: agent_start,
            hello_boot_ns: sys::boot_ns(),
        }),
    )?;

    let configure = match read_frame(&mut reader)? {
        Some(Frame {
            body: Some(Body::Configure(configure)),
            ..
        }) => configure,
        Some(other) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected configure, got {other:?}"),
            ));
        }
        None => return Err(io::Error::other("shim closed before configure")),
    };

    let table = Arc::new(Table::new());
    let served = apply(&configure)
        .inspect_err(|e| {
            // Tell the shim why before giving up, so the failure is not
            // only in the console log.
            let message = e.to_string();
            let _ = send(&link, Body::Error(ProtoError { message }));
        })
        .and_then(|ready| {
            let reaping = Arc::clone(&table);
            thread::Builder::new()
                .name("reaper".to_owned())
                .spawn(move || reaper::run(reaping))?;
            send(&link, Body::Ready(ready))
        })
        .and_then(|()| serve(&mut reader, &link, &table));
    match served {
        // The shutdown ran, and the shim was told how it went.
        Ok(()) => Ok(()),
        Err(e) => {
            if MOUNTED.load(Ordering::SeqCst) {
                let (_, detail) = teardown(&table, ORPHANED_GRACE_MS);
                if !detail.is_empty() {
                    eprintln!("enclo-agent: {detail}");
                }
            }
            Err(e)
        }
    }
}

/// Reads and dispatches frames until the shim asks for a power-off, which
/// is the one way this returns without an error. The caller unmounts after
/// every other way out.
fn serve(reader: &mut File, link: &Arc<Wire>, table: &Arc<Table>) -> io::Result<()> {
    loop {
        let frame = read_frame(reader)?
            .ok_or_else(|| io::Error::other("the shim went away without a poweroff"))?;
        let stream = frame.stream;
        match frame.body {
            Some(Body::ExecStart(start)) => exec::spawn(link, table, stream, start),
            Some(Body::ExecSignal(signal)) => {
                // Under the table's lock, so the group cannot be collected
                // and its number reused between the check and the kill.
                let slots = table.lock();
                if let Some(pgid) = slots.signal_target(stream) {
                    if let Err(e) = sys::signal_group(pgid, signal.signal) {
                        eprintln!("enclo-agent: {e}");
                    }
                }
            }
            Some(Body::ExecStdin(input)) => {
                let slots = table.lock();
                let Some(queue) = slots.stdin(stream) else {
                    continue;
                };
                if queue.push(input.data, input.eof).is_err() {
                    // The shim sent far more than it was granted. Holding
                    // it all would let it fill the guest's memory.
                    eprintln!("enclo-agent: stream {stream} overran its stdin credit");
                    if let Some(pgid) = slots.signal_target(stream) {
                        let _ = sys::signal_group(pgid, libc::SIGKILL);
                    }
                    queue.close();
                }
            }
            Some(Body::ExecWindow(window)) => {
                if let Some(credit) = table.lock().credit(stream) {
                    credit.grant(window.bytes);
                }
            }
            Some(Body::Poweroff(poweroff)) => {
                let (clean, detail) = teardown(table, poweroff.grace_ms);
                if !detail.is_empty() {
                    eprintln!("enclo-agent: {detail}");
                }
                let bye = Frame::control(Body::Bye(Bye { clean, detail }));
                if link.send_within(&bye, BYE_WAIT) {
                    wait_for_hangup(reader);
                }
                return Ok(());
            }
            Some(Body::FsFreeze(freeze)) => {
                let timeout = Duration::from_millis(u64::from(freeze.timeout_ms));
                answer_freeze(link, move || sys::freeze(RW_DIR, timeout));
            }
            Some(Body::FsThaw(_)) => answer_freeze(link, || sys::thaw(RW_DIR, false)),
            Some(Body::Clock(clock)) => {
                if clock.unix_ns != 0 {
                    if let Err(e) = sys::set_clock(clock.unix_ns) {
                        eprintln!("enclo-agent: {e}");
                    }
                }
            }
            other => eprintln!("enclo-agent: ignoring unexpected frame {other:?}"),
        }
    }
}

/// Runs a freeze or a thaw on a thread of its own and sends the answer. A
/// freeze waits for every write in progress, which the reader must not.
fn answer_freeze(link: &Arc<Wire>, request: impl FnOnce() -> sys::FreezeAnswer + Send + 'static) {
    let answering = Arc::clone(link);
    let started = thread::Builder::new()
        .name("freeze".to_owned())
        .spawn(move || {
            let answer = request();
            answering.send(&Frame::control(Body::FsState(FsState {
                frozen: answer.frozen,
                auto_thawed: answer.auto_thawed,
                error: answer.error,
            })));
        });
    if let Err(e) = started {
        // Nothing was frozen or thawed. The shim still gets its answer.
        link.send(&Frame::control(Body::FsState(FsState {
            frozen: false,
            auto_thawed: false,
            error: format!("the agent could not start a thread: {e}"),
        })));
    }
}

fn apply(configure: &Configure) -> io::Result<Ready> {
    let configure_boot_ns = sys::boot_ns();

    if !configure.hostname.is_empty() {
        sys::set_hostname(&configure.hostname)?;
    }
    if configure.clock_unix_ns != 0 {
        sys::set_clock(configure.clock_unix_ns)?;
    }

    let root = configure
        .root
        .as_ref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "configure has no root"))?;
    mount_root(root)?;
    let root_mounted_boot_ns = sys::boot_ns();

    if let Some(network) = &configure.network {
        configure_network(network)?;
    }
    let network_up_boot_ns = sys::boot_ns();
    // A hook that cannot start is the image's problem, and the sandbox
    // still serves commands.
    if let Err(e) = start_boot_hook() {
        eprintln!("enclo-agent: the image's boot hook did not start: {e}");
    }

    Ok(Ready {
        kernel_release: fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default(),
        filesystems: kernel_filesystems(),
        configure_boot_ns,
        root_mounted_boot_ns,
        network_up_boot_ns,
        pid: std::process::id(),
    })
}

/// Stacks the writable disk on the read-only root image with overlayfs.
fn mount_root(root: &RootMount) -> io::Result<()> {
    // The kernel refuses pivot_root to a process whose root sits on a
    // shared mount, and a mount made under a shared one is shared too. A
    // container runtime in the sandbox needs pivot_root, and nothing here
    // needs a mount to propagate, so every mount is private, and so is
    // each one made after this.
    sys::mount("none", "/", None, libc::MS_REC | libc::MS_PRIVATE, None)?;
    sys::mount(
        "tmpfs",
        RUN_DIR,
        Some("tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some("mode=0755"),
    )?;
    MOUNTED.store(true, Ordering::SeqCst);
    for dir in [LOWER_DIR, RW_DIR, ROOT_DIR] {
        fs::create_dir_all(dir)?;
    }

    sys::mount(
        &root.lower_device,
        LOWER_DIR,
        Some(&root.lower_fstype),
        libc::MS_RDONLY,
        None,
    )?;
    let _ = UPPER_DEVICE.set(root.upper_device.clone());
    sys::mount(
        &root.upper_device,
        RW_DIR,
        Some(&root.upper_fstype),
        0,
        (root.upper_fstype == "ext4").then_some(EXT4_OPTIONS),
    )?;
    for dir in [UPPER_DIR, WORK_DIR] {
        fs::create_dir_all(dir)?;
    }

    let options = format!("lowerdir={LOWER_DIR},upperdir={UPPER_DIR},workdir={WORK_DIR}");
    sys::mount("overlay", ROOT_DIR, Some("overlay"), 0, Some(&options))?;

    for name in BOUND {
        let target = format!("{ROOT_DIR}/{name}");
        fs::create_dir_all(&target)?;
        sys::mount(
            &format!("/{name}"),
            &target,
            None,
            libc::MS_BIND | libc::MS_REC,
            None,
        )?;
    }

    for (path, name) in ON_DISK {
        let target = format!("{ROOT_DIR}/{path}");
        // A real directory only: a link could point the bind anywhere.
        if !fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let source = format!("{RW_DIR}/{name}");
        if !Path::new(&source).is_dir() {
            fs::create_dir(&source)?;
            // The directory in the image says who may enter it.
            let mode = fs::metadata(&target)?.permissions().mode() & 0o7777;
            fs::set_permissions(&source, fs::Permissions::from_mode(mode))?;
        }
        sys::mount(&source, &target, None, libc::MS_BIND, None)?;
    }

    // Last, so the namespace starts with every mount above. A guest
    // without one still serves commands, from a chroot.
    match sys::make_root_namespace(ROOT_DIR, WORKLOAD_NS) {
        Ok(()) => NAMESPACED.store(true, Ordering::SeqCst),
        Err(e) => eprintln!("enclo-agent: commands run in a chroot: {e}"),
    }
    Ok(())
}

/// Puts a child of the agent in the workload root, by its namespace when
/// there is one and by chroot when not. The caller opens `ns` before the
/// fork. Async-signal-safe.
///
/// # Safety
///
/// For the time between fork and exec: it makes system calls only.
pub unsafe fn enter_workload(ns: Option<std::os::fd::RawFd>, root: &std::ffi::CStr) -> bool {
    // SAFETY: system calls on a descriptor and a string the caller owns.
    unsafe {
        match ns {
            Some(fd) => sys::enter_namespace(fd) == 0,
            None => libc::chroot(root.as_ptr()) == 0 && libc::chdir(c"/".as_ptr()) == 0,
        }
    }
}

/// The workload's namespace, opened for a child to join, when there is one.
pub fn workload_ns() -> io::Result<Option<File>> {
    if NAMESPACED.load(Ordering::SeqCst) {
        File::open(WORKLOAD_NS).map(Some)
    } else {
        Ok(None)
    }
}

/// Starts the image's boot hook, when it has one, and returns at once. It
/// runs as root in the workload root, in a session of its own, with the
/// image's environment. Nothing waits for it: the reaper collects it like
/// any other orphan, and a power-off ends it with everything else.
fn start_boot_hook() -> io::Result<()> {
    let root = Path::new(ROOT_DIR);
    let hook = root.join(BOOT_HOOK.trim_start_matches('/'));
    match fs::metadata(&hook) {
        Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => {}
        _ => return Ok(()),
    }
    let log_path = root.join(BOOT_LOG);
    if let Some(dir) = log_path.parent() {
        fs::create_dir_all(dir)?;
    }
    let log = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)?;
    let mut command = Command::new(BOOT_HOOK);
    command
        .env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .envs(user::image_env(root))
        .env("HOME", "/root")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let root = std::ffi::CString::new(ROOT_DIR).expect("constant has no NUL");
    let ns = workload_ns()?;
    let ns_fd = ns.as_ref().map(AsRawFd::as_raw_fd);
    // SAFETY: setsid and the calls of enter_workload are async-signal-safe,
    // and the string and the descriptor were made before the fork.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 || !enter_workload(ns_fd, &root) {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Dropped without a wait: the reaper collects it.
    command.spawn().map(drop)
}

fn parse_v4(what: &str, value: &str) -> io::Result<Ipv4Addr> {
    value.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} {value:?} is not an IPv4 address"),
        )
    })
}

fn configure_network(network: &Network) -> io::Result<()> {
    sys::configure_interface(
        &network.interface,
        parse_v4("address", &network.address)?,
        network.prefix_len,
        parse_v4("gateway", &network.gateway)?,
    )?;

    let mut resolv = String::new();
    for server in &network.dns {
        parse_v4("dns server", server)?;
        resolv.push_str(&format!("nameserver {server}\n"));
    }
    fs::create_dir_all(format!("{ROOT_DIR}/etc"))?;
    // An image may ship resolv.conf as a symlink. Replace it instead of
    // writing through it to somewhere unexpected.
    let path = format!("{ROOT_DIR}/etc/resolv.conf");
    let _ = fs::remove_file(&path);
    fs::write(&path, resolv)
}

fn kernel_filesystems() -> Vec<String> {
    fs::read_to_string("/proc/filesystems")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_whitespace().last().map(str::to_owned))
        .collect()
}

/// Whether any process but the agent can still hold a file of the workload.
fn workload_is_gone() -> bool {
    let Ok(dir) = fs::read_dir("/proc") else {
        return true;
    };
    !dir.filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()))
        .filter(|&pid| pid != 1)
        .any(|pid| {
            fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| table::stat_holds_files(&stat))
        })
}

/// Polls `done` every few milliseconds until it holds or `patience` is over.
fn wait_until(patience: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + patience;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Unmounts `target`, trying again for a moment while the kernel says it
/// is busy. Something that is not mounted counts as unmounted: the boot may
/// have failed before it got that far.
fn unmount(target: &[u8], flags: libc::c_int) -> io::Result<()> {
    let mut result = Ok(());
    wait_until(UNMOUNT_WAIT, || {
        result = sys::umount(target, flags);
        Tried::of(&result) != Tried::Busy
    });
    match Tried::of(&result) {
        Tried::NotMounted => Ok(()),
        _ => result,
    }
}

/// Detaches everything that has to go before the workload root can be
/// unmounted: the three kernel filesystems bound into it, and whatever a
/// command mounted there. A mount outlives the processes of the command
/// that made it, and one left inside the root would keep the overlay busy,
/// and with it the writable disk.
///
/// They are detached, not unmounted: what a command mounted may be busy for
/// reasons of its own, and all that matters here is that it stops holding
/// the root. The unmounts of the root and of the disk are the checked ones.
fn clear_the_root(problems: &mut Vec<String>) {
    let detach = |targets: Vec<Vec<u8>>| -> Vec<String> {
        targets
            .iter()
            .filter_map(|target| unmount(target, libc::MNT_DETACH).err())
            .map(|e| e.to_string())
            .collect()
    };
    let mut failed = Vec::new();
    // One pass does it. The listing is read again to see that it did, and
    // to take what a mount that was in the way had hidden from the first.
    for _ in 0..DETACH_PASSES {
        let listing = match fs::read("/proc/self/mountinfo") {
            Ok(listing) => listing,
            // The agent's own `/proc` is gone, which only a workload that
            // left its root can have done. The binds are what is known to
            // be there.
            Err(e) => {
                problems.push(format!("reading the mounts: {e}"));
                let bound = BOUND.map(|name| format!("{ROOT_DIR}/{name}").into_bytes());
                failed = detach(bound.to_vec());
                break;
            }
        };
        let targets = mounts::in_the_way(&listing, ROOT_DIR);
        if targets.is_empty() {
            return;
        }
        failed = detach(targets);
    }
    problems.append(&mut failed);
}

/// The system calls behind [`mounts::release_disk`].
struct Mounts;

impl mounts::Kernel for Mounts {
    fn unmount(&mut self, target: &str) -> io::Result<()> {
        unmount(target.as_bytes(), 0)
    }

    fn remount_read_only(&mut self, target: &str) -> io::Result<()> {
        sys::remount_ro(target)
    }

    fn disk_in_use(&mut self) -> io::Result<bool> {
        // Never set means the boot failed before the disk was mounted.
        let Some(device) = UPPER_DEVICE.get() else {
            return Ok(false);
        };
        // The kernel lets go of the device a moment after the unmount
        // returns, so one busy answer is not the last word.
        let mut answer = Ok(true);
        wait_until(UNMOUNT_WAIT, || {
            answer = sys::device_in_use(device);
            !matches!(answer, Ok(true))
        });
        answer
    }
}

/// Ends the workload and unmounts everything, so the writable disk is left
/// as a clean filesystem. Returns whether it is, and what went wrong.
///
/// With a grace, every process first gets SIGTERM and that long to finish
/// its work. Then all of them are killed, which also closes every pipe, so
/// each command still open sends its exit before this returns.
///
/// The disk counts as clean when it is unmounted, or read-only when it
/// could not be: either way its journal is flushed and nothing writes to it
/// again. [`mounts::release_disk`] decides which it is.
fn teardown(table: &Table, grace_ms: u32) -> (bool, String) {
    let mut problems: Vec<String> = Vec::new();
    {
        let slots = &mut *table.lock();
        // No command starts from here on, and output that waits for a
        // reader is dropped: its command is about to be killed.
        slots.close();
        slots.release_all();
    }
    // A frozen filesystem cannot be synced or unmounted.
    let thawed = sys::thaw(RW_DIR, true);
    if !thawed.error.is_empty() {
        problems.push(thawed.error);
    }

    if grace_ms > 0 && !workload_is_gone() {
        sys::terminate_everything_else();
        wait_until(Duration::from_millis(u64::from(grace_ms)), workload_is_gone);
    }
    sys::kill_everything_else();
    if !wait_until(KILL_WAIT, workload_is_gone) {
        problems.push(format!(
            "processes were still running {}s after SIGKILL",
            KILL_WAIT.as_secs()
        ));
    }
    // The reaper collects them, each finisher sends its exit, and the entry
    // goes. The shim hears how every command ended before it hears bye.
    wait_until(EXIT_WAIT, || table.lock().is_empty());

    sys::sync();
    clear_the_root(&mut problems);
    // With no process left in it, the namespace goes with its pin, and
    // with it every mount a command made there.
    if NAMESPACED.load(Ordering::SeqCst) {
        if let Err(e) = unmount(WORKLOAD_NS.as_bytes(), libc::MNT_DETACH) {
            problems.push(e.to_string());
        }
    }
    let clean = mounts::release_disk(&mut Mounts, ROOT_DIR, RW_DIR, &mut problems);
    if let Err(e) = unmount(LOWER_DIR.as_bytes(), 0) {
        problems.push(e.to_string());
    }
    (clean, problems.join("; "))
}

/// Blocks until the shim closes the connection or `BYE_WAIT` passes. The shim
/// closes it once it has read the bye, so this normally returns at once.
fn wait_for_hangup(reader: &mut File) {
    if sys::set_recv_timeout(reader.as_raw_fd(), BYE_WAIT).is_err() {
        return;
    }
    let mut scratch = [0u8; 64];
    while matches!(reader.read(&mut scratch), Ok(n) if n > 0) {}
}
