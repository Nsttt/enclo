//! Thin wrappers over the Linux system calls the agent needs. Each one turns a
//! failure into an `io::Error` that says which call failed on what.

use std::ffi::{CString, c_char, c_int, c_short, c_ulong, c_ushort, c_void};
use std::io;
use std::mem;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

fn cstr(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"))
}

fn os_error(what: impl AsRef<str>) -> io::Error {
    let err = io::Error::last_os_error();
    io::Error::new(err.kind(), format!("{}: {err}", what.as_ref()))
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

pub fn umount(target: &str, flags: c_int) -> io::Result<()> {
    let c_target = cstr(target)?;
    // SAFETY: `c_target` is a live NUL-terminated string.
    if unsafe { libc::umount2(c_target.as_ptr(), flags) } != 0 {
        return Err(os_error(format!("umount {target}")));
    }
    Ok(())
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

/// Sends SIGKILL to every process except this one. Only meaningful as PID 1.
pub fn kill_everything_else() {
    // SAFETY: kill(-1) from PID 1 signals every other process and cannot
    // affect the caller.
    unsafe { libc::kill(-1, libc::SIGKILL) };
}

/// Collects every child that has already exited. PID 1 inherits orphans.
pub fn reap_zombies() {
    // SAFETY: waitpid with WNOHANG never blocks and tolerates a null status.
    while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
}

/// Flushes filesystems and stops the guest. Never returns.
///
/// This uses a restart, not a power-off, because that is the exit libkrun's
/// own init uses and so the one its VMM is known to turn into a process exit
/// on every architecture.
pub fn stop_guest() -> ! {
    // SAFETY: sync and reboot take no pointers. As PID 1 we are allowed to
    // reboot, and nothing runs after it.
    unsafe {
        libc::sync();
        libc::reboot(libc::LINUX_REBOOT_CMD_RESTART);
    }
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

    // SAFETY: plain socket creation. The result is checked before use.
    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(os_error("socket(AF_INET)"));
    }
    // SAFETY: `raw` is a fresh descriptor nobody else owns.
    let sock = unsafe { OwnedFd::from_raw_fd(raw) };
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
    ioctl(fd, SIOCSIFFLAGS, &mut req, &format!("bring up {interface}"))?;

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
