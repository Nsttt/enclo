//! Thin wrappers over the Linux system calls the agent needs. Each one turns a
//! failure into an `io::Error` that says which call failed on what.

use std::ffi::{CString, c_char, c_int, c_short, c_ulong, c_ushort, c_void};
use std::io;
use std::mem;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Mutex;
use std::time::Duration;

use crate::mounts;

fn cstr(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"))
}

/// The error of the call that just failed, with `what` in front of it. A
/// caller that has to tell errors apart reads the kind, as
/// `mounts::Tried::of` does: the number does not survive this.
fn os_error(what: impl AsRef<str>) -> io::Error {
    mounts::described(what.as_ref(), &io::Error::last_os_error())
}

/// Nanoseconds since the guest kernel started.
pub fn boot_ns() -> u64 {
    let mut ts: libc::timespec = unsafe { mem::zeroed() };
    // SAFETY: `ts` is a valid timespec and CLOCK_BOOTTIME always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub fn mount(
    source: &str,
    target: &str,
    fstype: Option<&str>,
    flags: c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let c_source = cstr(source)?;
    let c_target = cstr(target)?;
    let c_fstype = fstype.map(cstr).transpose()?;
    let c_data = data.map(cstr).transpose()?;
    // SAFETY: every pointer is a live NUL-terminated string or null.
    let rc = unsafe {
        libc::mount(
            c_source.as_ptr(),
            c_target.as_ptr(),
            c_fstype.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            flags,
            c_data
                .as_ref()
                .map_or(std::ptr::null(), |s| s.as_ptr().cast::<c_void>()),
        )
    };
    if rc != 0 {
        return Err(os_error(format!(
            "mount {source} on {target} ({})",
            fstype.unwrap_or("bind")
        )));
    }
    Ok(())
}

/// Unmounts `target`, which is bytes because a workload names its own mount
/// points.
pub fn umount(target: &[u8], flags: c_int) -> io::Result<()> {
    let c_target = CString::new(target)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"))?;
    // SAFETY: `c_target` is a live NUL-terminated string.
    if unsafe { libc::umount2(c_target.as_ptr(), flags) } != 0 {
        return Err(os_error(format!(
            "umount {}",
            String::from_utf8_lossy(target)
        )));
    }
    Ok(())
}

/// Makes the workload's mount namespace: a copy of this one whose root is
/// `root`, as a real system's is, and pins it with a bind mount on `pin`,
/// a file in this namespace. A command enters it with [`enter_namespace`].
///
/// A child does the work, because a process with threads, as the agent
/// has, cannot leave its mount namespace. It copies the namespace, turns
/// `root` into the namespace's root with pivot_root, drops the old root
/// beneath it, and waits for the agent to pin the result.
///
/// A chroot would do for most programs, and enclo used one. But a process
/// that joins a namespace with setns lands at the namespace's root, so in
/// a chroot `docker exec` finds the agent's system image there and not the
/// container.
pub fn make_root_namespace(root: &str, pin: &str) -> io::Result<()> {
    let c_root = cstr(root)?;
    let c_dot = cstr(".")?;
    let c_slash = cstr("/")?;
    std::fs::File::create(pin)?;
    let mut ready = [0 as c_int; 2];
    let mut go = [0 as c_int; 2];
    // SAFETY: two arrays of two descriptors each.
    if unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) } != 0
        || unsafe { libc::pipe2(go.as_mut_ptr(), libc::O_CLOEXEC) } != 0
    {
        return Err(os_error("pipe"));
    }
    // SAFETY: the child calls only async-signal-safe functions, on memory
    // allocated before the fork, and ends with _exit.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(os_error("fork"));
    }
    if pid == 0 {
        // SAFETY: as above.
        unsafe {
            let ok = libc::unshare(libc::CLONE_NEWNS) == 0
                && libc::chdir(c_root.as_ptr()) == 0
                && libc::syscall(libc::SYS_pivot_root, c_dot.as_ptr(), c_dot.as_ptr()) == 0
                && libc::umount2(c_dot.as_ptr(), libc::MNT_DETACH) == 0
                && libc::chdir(c_slash.as_ptr()) == 0;
            let byte: u8 = u8::from(ok);
            libc::write(ready[1], (&byte as *const u8).cast(), 1);
            let mut scratch = 0u8;
            libc::read(go[0], (&mut scratch as *mut u8).cast(), 1);
            libc::_exit(0);
        }
    }
    // SAFETY: descriptors this process made above, each closed once.
    unsafe {
        libc::close(ready[1]);
        libc::close(go[0]);
    }
    let mut byte = 0u8;
    // SAFETY: one byte into a local.
    let read = unsafe { libc::read(ready[0], (&mut byte as *mut u8).cast(), 1) };
    let pinned = if read == 1 && byte == 1 {
        mount(
            &format!("/proc/{pid}/ns/mnt"),
            pin,
            None,
            libc::MS_BIND,
            None,
        )
    } else {
        Err(io::Error::other(
            "the child that makes the workload's mount namespace could not pivot into it",
        ))
    };
    // SAFETY: the release, then the wait for the child, which exits at once.
    unsafe {
        libc::write(go[1], [1u8].as_ptr().cast(), 1);
        libc::close(go[1]);
        libc::close(ready[0]);
        let mut status: c_int = 0;
        libc::waitpid(pid, &mut status, 0);
    }
    pinned
}

/// Joins the mount namespace pinned at `ns`, which puts the caller at its
/// root. Meant for a child between fork and exec, so it allocates nothing:
/// `ns` is a descriptor the parent opened.
///
/// # Safety
///
/// Async-signal-safe: it makes one system call.
pub unsafe fn enter_namespace(ns: RawFd) -> c_int {
    // SAFETY: setns on a descriptor; the kernel checks what it is.
    unsafe { libc::setns(ns, libc::CLONE_NEWNS) }
}

/// Whether some filesystem still holds the block device `device`.
///
/// An exclusive open of a block device is refused while a filesystem is
/// mounted from it, wherever that mount is and whether or not any directory
/// still leads to it. That makes it the one question whose answer is about
/// the disk itself and not about one mount point.
pub fn device_in_use(device: &str) -> io::Result<bool> {
    let c_device = cstr(device)?;
    // SAFETY: `c_device` is a live NUL-terminated string.
    let raw = unsafe {
        libc::open(
            c_device.as_ptr(),
            libc::O_RDONLY | libc::O_EXCL | libc::O_CLOEXEC,
        )
    };
    if raw >= 0 {
        // SAFETY: `raw` is a fresh descriptor nobody else owns.
        drop(unsafe { OwnedFd::from_raw_fd(raw) });
        return Ok(false);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EBUSY) {
        return Ok(true);
    }
    Err(mounts::described(&format!("open {device}"), &err))
}

/// Opens a vsock stream to `port` on the host.
pub fn connect_vsock(port: u32) -> io::Result<OwnedFd> {
    // SAFETY: plain socket creation. The result is checked before use.
    let raw = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(os_error("socket(AF_VSOCK)"));
    }
    // SAFETY: `raw` is a fresh descriptor nobody else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    // SAFETY: an all-zero sockaddr_vm is valid, and the fields set below are
    // the only ones the kernel reads.
    let mut addr: libc::sockaddr_vm = unsafe { mem::zeroed() };
    addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    addr.svm_cid = libc::VMADDR_CID_HOST;
    addr.svm_port = port;
    // SAFETY: `addr` is a properly sized sockaddr_vm.
    let rc = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(os_error(format!("connect to host vsock port {port}")));
    }
    Ok(fd)
}

pub fn set_recv_timeout(fd: RawFd, timeout: Duration) -> io::Result<()> {
    let tv = libc::timeval {
        // Inferred casts: the libc crate is changing these types on musl.
        tv_sec: timeout.as_secs() as _,
        tv_usec: timeout.subsec_micros() as _,
    };
    // SAFETY: `tv` is a valid timeval of the size passed.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const tv).cast::<c_void>(),
            mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(os_error("setsockopt(SO_RCVTIMEO)"));
    }
    Ok(())
}

pub fn set_clock(unix_ns: u64) -> io::Result<()> {
    let ts = libc::timespec {
        tv_sec: (unix_ns / 1_000_000_000) as _,
        tv_nsec: (unix_ns % 1_000_000_000) as _,
    };
    // SAFETY: `ts` is a valid timespec.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
        return Err(os_error("clock_settime"));
    }
    Ok(())
}

pub fn set_hostname(name: &str) -> io::Result<()> {
    // SAFETY: the pointer and length describe `name`'s bytes.
    if unsafe { libc::sethostname(name.as_ptr().cast::<c_char>(), name.len()) } != 0 {
        return Err(os_error("sethostname"));
    }
    Ok(())
}

/// Sends `signal` to every process of a command's group.
pub fn signal_group(pgid: i32, signal: i32) -> io::Result<()> {
    // A group number of 0 or 1 would turn this into a signal to the agent's
    // own group or to every process in the guest.
    if pgid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{pgid} is not a command's process group"),
        ));
    }
    // SAFETY: kill takes no pointers.
    if unsafe { libc::kill(-pgid, signal) } != 0 {
        return Err(os_error(format!("kill(-{pgid}, {signal})")));
    }
    Ok(())
}

/// Sends SIGTERM to every process except this one, so each can save its
/// work. Only meaningful as PID 1.
pub fn terminate_everything_else() {
    // SAFETY: kill(-1) from PID 1 signals every other process and cannot
    // affect the caller.
    unsafe { libc::kill(-1, libc::SIGTERM) };
}

/// Sends SIGKILL to every process except this one. Only meaningful as PID 1.
pub fn kill_everything_else() {
    // SAFETY: as above.
    unsafe { libc::kill(-1, libc::SIGKILL) };
}

/// Blocks until some child has exited and returns its pid, leaving it to be
/// collected. The reaper looks first and collects second, under the exec
/// table's lock, so that no exit status is taken from under a spawn.
pub fn waitid_peek() -> io::Result<i32> {
    // SAFETY: an all-zero siginfo_t is valid, and waitid fills it in.
    let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
    // SAFETY: `info` is a valid siginfo_t for the call to write.
    let rc = unsafe { libc::waitid(libc::P_ALL, 0, &mut info, libc::WEXITED | libc::WNOWAIT) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: waitid succeeded without WNOHANG, so it described a child and
    // the pid field is set.
    Ok(unsafe { info.si_pid() })
}

/// Collects `pid` if it has exited and returns its wait status. `Ok(None)`
/// means it is still running.
pub fn reap(pid: i32) -> io::Result<Option<i32>> {
    let mut status: c_int = 0;
    // SAFETY: `status` is a valid place for the status, and WNOHANG never
    // blocks.
    match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
        0 => Ok(None),
        n if n > 0 => Ok(Some(status)),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Writes everything the kernel holds in memory to the disks.
pub fn sync() {
    // SAFETY: sync takes no arguments.
    unsafe { libc::sync() };
}

/// Makes a mounted filesystem read-only. This is what is left when it
/// cannot be unmounted: its journal is flushed and nothing writes to it
/// again, so the disk is as good as unmounted for whoever reads it next.
pub fn remount_ro(target: &str) -> io::Result<()> {
    let c_target = cstr(target)?;
    // SAFETY: the target is a live NUL-terminated string. A remount takes
    // no source, type or data.
    let rc = unsafe {
        libc::mount(
            std::ptr::null(),
            c_target.as_ptr(),
            std::ptr::null(),
            libc::MS_REMOUNT | libc::MS_RDONLY,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(os_error(format!("remount {target} read-only")));
    }
    Ok(())
}

/// Closes a socket in both directions, whoever else holds a descriptor for
/// it. A thread blocked in a read on it wakes up and sees the end.
pub fn shutdown_socket(fd: RawFd) {
    // SAFETY: shutdown takes no pointers. A failure leaves things as they
    // were, and there is nothing more to do about it here.
    unsafe { libc::shutdown(fd, libc::SHUT_RDWR) };
}

// --- Freezing the writable disk ---------------------------------------------
//
// A frozen filesystem has its journal flushed and takes no write, so a copy
// of its device mounts without a replay. The ioctl numbers are written out
// because the libc crate does not have them. They are `_IOWR('X', 119, int)`
// and `_IOWR('X', 120, int)`, the same on every architecture enclo runs on.

const FIFREEZE: c_ulong = 0xC004_5877;
const FITHAW: c_ulong = 0xC004_5878;

/// The longest a freeze is held without the shim saying so again.
pub const MAX_FREEZE: Duration = Duration::from_secs(120);

fn freeze_ioctl(mount_point: &str, request: c_ulong, what: &str) -> io::Result<()> {
    // The descriptor is closed again at once: an open file on the
    // filesystem would stop it from being unmounted.
    let dir = std::fs::File::open(mount_point)
        .map_err(|e| io::Error::new(e.kind(), format!("open {mount_point}: {e}")))?;
    // SAFETY: both requests ignore their argument. The request type differs
    // between glibc and musl, hence the inferred cast.
    if unsafe { libc::ioctl(dir.as_raw_fd(), request as _, 0) } != 0 {
        return Err(os_error(format!("{what} {mount_point}")));
    }
    Ok(())
}

struct Freeze {
    frozen: bool,
    /// Moves with every request. A timer thaws only if it still holds the
    /// number of the freeze that started it.
    generation: u64,
    /// The last freeze ran into its timeout. Told once, to the next thaw.
    auto_thawed: bool,
    /// The shutdown has begun, and a filesystem frozen now would never be
    /// unmounted.
    closed: bool,
}

static FREEZE: Mutex<Freeze> = Mutex::new(Freeze {
    frozen: false,
    generation: 0,
    auto_thawed: false,
    closed: false,
});

fn freeze_state() -> std::sync::MutexGuard<'static, Freeze> {
    FREEZE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What a freeze or thaw request came to.
pub struct FreezeAnswer {
    pub frozen: bool,
    pub auto_thawed: bool,
    pub error: String,
}

/// Freezes the filesystem mounted at `mount_point` and starts a timer that
/// thaws it after `timeout`. A second freeze while one is held keeps it and
/// starts the time again.
///
/// The lock is held across the ioctl, which can take as long as writing out
/// everything that is dirty. A thaw that arrives meanwhile waits, and then
/// finds the truth.
pub fn freeze(mount_point: &'static str, timeout: Duration) -> FreezeAnswer {
    let timeout = if timeout.is_zero() {
        MAX_FREEZE
    } else {
        timeout.min(MAX_FREEZE)
    };
    let mut state = freeze_state();
    if state.closed {
        return FreezeAnswer {
            frozen: false,
            auto_thawed: false,
            error: "the sandbox is shutting down".to_owned(),
        };
    }
    state.generation += 1;
    state.auto_thawed = false;
    if !state.frozen {
        // The freeze writes out what is dirty while it holds every writer
        // back. Syncing first, with nobody held back, leaves it little to do.
        sync();
        if let Err(e) = freeze_ioctl(mount_point, FIFREEZE, "freeze") {
            return FreezeAnswer {
                frozen: false,
                auto_thawed: false,
                error: e.to_string(),
            };
        }
        state.frozen = true;
    }
    let generation = state.generation;
    let timer = std::thread::Builder::new()
        .name("thaw-timer".to_owned())
        .stack_size(64 * 1024)
        .spawn(move || {
            std::thread::sleep(timeout);
            let mut state = freeze_state();
            if !state.frozen || state.generation != generation {
                return;
            }
            if let Err(e) = freeze_ioctl(mount_point, FITHAW, "thaw") {
                eprintln!("enclo-agent: the freeze timed out and {e}");
            }
            state.frozen = false;
            state.auto_thawed = true;
        });
    if let Err(e) = timer {
        // Without the timer nothing bounds the freeze, so it is not kept.
        let _ = freeze_ioctl(mount_point, FITHAW, "thaw");
        state.frozen = false;
        return FreezeAnswer {
            frozen: false,
            auto_thawed: false,
            error: format!("starting the thaw timer: {e}"),
        };
    }
    FreezeAnswer {
        frozen: true,
        auto_thawed: false,
        error: String::new(),
    }
}

/// Thaws the filesystem if it is frozen. With `closing`, no later freeze is
/// accepted: the shutdown calls it that way before it unmounts.
pub fn thaw(mount_point: &str, closing: bool) -> FreezeAnswer {
    let mut state = freeze_state();
    state.closed |= closing;
    state.generation += 1;
    let auto_thawed = mem::take(&mut state.auto_thawed);
    if !state.frozen {
        return FreezeAnswer {
            frozen: false,
            auto_thawed,
            error: String::new(),
        };
    }
    match freeze_ioctl(mount_point, FITHAW, "thaw") {
        Ok(()) => {
            state.frozen = false;
            FreezeAnswer {
                frozen: false,
                auto_thawed: false,
                error: String::new(),
            }
        }
        Err(e) => FreezeAnswer {
            frozen: true,
            auto_thawed: false,
            error: e.to_string(),
        },
    }
}

/// Flushes filesystems and stops the guest. Never returns.
///
/// This uses a restart, not a power-off, because that is the exit libkrun's
/// own init uses and so the one its VMM is known to turn into a process exit
/// on every architecture.
pub fn stop_guest() -> ! {
    sync();
    // SAFETY: reboot takes no pointers. As PID 1 we are allowed to reboot,
    // and nothing runs after it.
    unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_RESTART) };
    // If the reboot call failed there is nothing sensible left to do. Exiting
    // PID 1 panics the kernel, which also ends the VM.
    std::process::exit(1)
}

// --- Network configuration -------------------------------------------------
//
// The classic ioctl interface is enough for one address and one route, and it
// avoids a netlink dependency. These structs mirror the kernel's `struct
// ifreq` and `struct rtentry`, whose layouts are frozen ABI.

const SIOCADDRT: c_ulong = 0x890B;
const SIOCGIFFLAGS: c_ulong = 0x8913;
const SIOCSIFFLAGS: c_ulong = 0x8914;
const SIOCSIFADDR: c_ulong = 0x8916;
const SIOCSIFNETMASK: c_ulong = 0x891C;

const RTF_UP: c_ushort = 0x1;
const RTF_GATEWAY: c_ushort = 0x2;

#[repr(C)]
union IfReqData {
    addr: libc::sockaddr,
    flags: c_short,
    // Pads the union to the kernel's 24 bytes and 8-byte alignment.
    _pad: [u64; 3],
}

#[repr(C)]
struct IfReq {
    name: [c_char; libc::IFNAMSIZ],
    data: IfReqData,
}

#[repr(C)]
struct RtEntry {
    rt_pad1: c_ulong,
    rt_dst: libc::sockaddr,
    rt_gateway: libc::sockaddr,
    rt_genmask: libc::sockaddr,
    rt_flags: c_ushort,
    rt_pad2: c_short,
    rt_pad3: c_ulong,
    rt_pad4: *mut c_void,
    rt_metric: c_short,
    rt_dev: *mut c_char,
    rt_mtu: c_ulong,
    rt_window: c_ulong,
    rt_irtt: c_ushort,
}

fn sockaddr_v4(ip: Ipv4Addr) -> libc::sockaddr {
    let sin = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from(ip).to_be(),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: sockaddr_in and sockaddr are both 16 bytes of plain data.
    unsafe { mem::transmute::<libc::sockaddr_in, libc::sockaddr>(sin) }
}

fn ifreq(name: &str) -> io::Result<IfReq> {
    if name.is_empty() || name.len() >= libc::IFNAMSIZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("bad interface name {name:?}"),
        ));
    }
    // SAFETY: an all-zero IfReq is valid for every field.
    let mut req: IfReq = unsafe { mem::zeroed() };
    for (dst, src) in req.name.iter_mut().zip(name.bytes()) {
        *dst = src as c_char;
    }
    Ok(req)
}

fn ioctl<T>(fd: RawFd, request: c_ulong, arg: &mut T, what: &str) -> io::Result<()> {
    // SAFETY: `arg` points at the struct this request expects, and the kernel
    // writes at most that struct's size. The request type differs between
    // glibc and musl, hence the inferred cast.
    if unsafe { libc::ioctl(fd, request as _, arg as *mut T) } != 0 {
        return Err(os_error(what));
    }
    Ok(())
}

fn inet_socket() -> io::Result<OwnedFd> {
    // SAFETY: plain socket creation. The result is checked before use.
    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(os_error("socket(AF_INET)"));
    }
    // SAFETY: `raw` is a fresh descriptor nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn bring_up(fd: RawFd, interface: &str) -> io::Result<()> {
    let mut req = ifreq(interface)?;
    ioctl(
        fd,
        SIOCGIFFLAGS,
        &mut req,
        &format!("get flags of {interface}"),
    )?;
    // SAFETY: SIOCGIFFLAGS filled the `flags` member.
    let flags = unsafe { req.data.flags };
    req.data.flags = flags | (libc::IFF_UP | libc::IFF_RUNNING) as c_short;
    ioctl(fd, SIOCSIFFLAGS, &mut req, &format!("bring up {interface}"))
}

/// Brings `interface` up, as it is.
pub fn link_up(interface: &str) -> io::Result<()> {
    let sock = inet_socket()?;
    bring_up(sock.as_raw_fd(), interface)
}

/// Assigns `address/prefix_len` to `interface`, brings it up, and adds a
/// default route through `gateway`.
pub fn configure_interface(
    interface: &str,
    address: Ipv4Addr,
    prefix_len: u32,
    gateway: Ipv4Addr,
) -> io::Result<()> {
    if prefix_len > 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("bad prefix length {prefix_len}"),
        ));
    }
    let netmask = Ipv4Addr::from(u32::MAX.checked_shl(32 - prefix_len).unwrap_or(0));

    let sock = inet_socket()?;
    let fd = sock.as_raw_fd();

    let mut req = ifreq(interface)?;
    req.data.addr = sockaddr_v4(address);
    ioctl(
        fd,
        SIOCSIFADDR,
        &mut req,
        &format!("set address on {interface}"),
    )?;

    let mut req = ifreq(interface)?;
    req.data.addr = sockaddr_v4(netmask);
    ioctl(
        fd,
        SIOCSIFNETMASK,
        &mut req,
        &format!("set netmask on {interface}"),
    )?;

    bring_up(fd, interface)?;

    let device = cstr(interface)?;
    // SAFETY: an all-zero RtEntry is valid for every field.
    let mut route: RtEntry = unsafe { mem::zeroed() };
    route.rt_dst = sockaddr_v4(Ipv4Addr::UNSPECIFIED);
    route.rt_genmask = sockaddr_v4(Ipv4Addr::UNSPECIFIED);
    route.rt_gateway = sockaddr_v4(gateway);
    route.rt_flags = RTF_UP | RTF_GATEWAY;
    // The kernel only reads through this pointer during the ioctl.
    route.rt_dev = device.as_ptr().cast_mut();
    ioctl(
        fd,
        SIOCADDRT,
        &mut route,
        &format!("add default route via {gateway}"),
    )?;
    Ok(())
}
