//! Boots one microVM through libkrun. This is the only crate that links it.
//!
//! Written against the libkrun 1.19.x release header and its context API. The
//! builder API on libkrun's main branch is a different shape and is not used.
//!
//! There are two things to use. Describe a VM with [`VmConfig`], then call
//! [`enter`]. `krun_start_enter` takes over the calling process and ends
//! it with `_exit` when the guest stops, so `enter` never returns on success
//! and no destructor or `atexit` handler in the process runs afterwards. That
//! is why one process hosts exactly one VM.
//!
//! Milestone 0 scope: there is no trait here yet. The design calls for one, so
//! a second VMM could slot in behind it, but with a single implementation and
//! no pause or resume in this libkrun release, the crate boundary is the
//! abstraction. No libkrun type crosses it.

use std::convert::Infallible;
use std::ffi::{CString, c_char, c_int};
use std::fmt;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

mod ffi {
    use std::ffi::{c_char, c_int};

    pub const KRUN_DISK_FORMAT_RAW: u32 = 0;

    // Signatures copied from include/libkrun.h at v1.19.4.
    unsafe extern "C" {
        pub fn krun_set_log_level(level: u32) -> i32;
        pub fn krun_create_ctx() -> i32;
        pub fn krun_free_ctx(ctx_id: u32) -> i32;
        pub fn krun_set_vm_config(ctx_id: u32, num_vcpus: u8, ram_mib: u32) -> i32;
        pub fn krun_add_disk2(
            ctx_id: u32,
            block_id: *const c_char,
            disk_path: *const c_char,
            disk_format: u32,
            read_only: bool,
        ) -> i32;
        pub fn krun_set_root_disk_remount(
            ctx_id: u32,
            device: *const c_char,
            fstype: *const c_char,
            options: *const c_char,
        ) -> i32;
        pub fn krun_add_net_unixstream(
            ctx_id: u32,
            c_path: *const c_char,
            fd: c_int,
            c_mac: *mut u8,
            features: u32,
            flags: u32,
        ) -> i32;
        pub fn krun_disable_implicit_vsock(ctx_id: u32) -> i32;
        pub fn krun_add_vsock(ctx_id: u32, tsi_features: u32) -> i32;
        pub fn krun_add_vsock_port2(
            ctx_id: u32,
            port: u32,
            c_filepath: *const c_char,
            listen: bool,
        ) -> i32;
        pub fn krun_set_console_output(ctx_id: u32, c_filepath: *const c_char) -> i32;
        pub fn krun_set_exec(
            ctx_id: u32,
            exec_path: *const c_char,
            argv: *const *const c_char,
            envp: *const *const c_char,
        ) -> i32;
        pub fn krun_start_enter(ctx_id: u32) -> i32;
    }
}

/// libkrun reads argument and environment arrays as slices of this many
/// pointers, whatever their real length. Arrays handed to it are padded to
/// this size so that read stays in bounds.
const KRUN_MAX_ARGS: usize = 4096;

/// How much libkrun itself logs to stderr.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogLevel {
    Off,
    #[default]
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

/// One virtio-blk device. Devices appear in the guest as `/dev/vda`,
/// `/dev/vdb`, and so on, in the order they are listed.
#[derive(Clone, Debug)]
pub struct Disk {
    /// A label for the device. libkrun requires one and does not expose it.
    pub id: String,
    /// A raw image. Other formats are refused: a non-raw image can name other
    /// host files, and a guest with write access can forge one.
    pub path: PathBuf,
    pub read_only: bool,
}

/// The block device the guest kernel's first root is switched to.
#[derive(Clone, Debug)]
pub struct RootDisk {
    /// Guest device path, for example `/dev/vda`.
    pub device: String,
    pub fstype: String,
    /// Comma-separated mount options, passed as the mount data string.
    pub options: Option<String>,
}

/// The program that becomes PID 1 once the root disk is mounted.
#[derive(Clone, Debug)]
pub struct Init {
    /// Path inside the root disk.
    pub path: String,
    pub args: Vec<String>,
    /// `KEY=VALUE` entries. These travel on the kernel command line.
    pub env: Vec<String>,
}

/// A virtio-net device backed by one end of a Unix stream socket pair. Each
/// Ethernet frame on the socket is prefixed with its length as a big-endian
/// `u32`.
#[derive(Debug)]
pub struct NetDevice {
    /// The VMM's end of the pair. libkrun takes ownership.
    pub socket: OwnedFd,
    pub mac: [u8; 6],
}

/// A guest vsock port forwarded to a Unix socket on the host. When the guest
/// connects to `port`, libkrun connects to `socket_path`, which must already
/// be listening.
#[derive(Clone, Debug)]
pub struct VsockPort {
    pub port: u32,
    pub socket_path: PathBuf,
}

#[derive(Debug)]
pub struct VmConfig {
    pub vcpus: u8,
    pub memory_mib: u32,
    pub disks: Vec<Disk>,
    pub root: RootDisk,
    pub init: Init,
    /// `None` gives the guest no network device at all.
    pub net: Option<NetDevice>,
    pub vsock_ports: Vec<VsockPort>,
    /// Guest console output is written here. Guest stdin is not connected.
    pub console_log: PathBuf,
    pub log_level: LogLevel,
}

/// A libkrun call that returned an error.
#[derive(Debug)]
pub struct Error {
    call: &'static str,
    errno: i32,
    detail: Option<String>,
}

impl Error {
    fn invalid(call: &'static str, detail: impl Into<String>) -> Self {
        Error {
            call,
            errno: libc::EINVAL,
            detail: Some(detail.into()),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let os = std::io::Error::from_raw_os_error(self.errno);
        write!(f, "{} failed: {os}", self.call)?;
        if let Some(detail) = &self.detail {
            write!(f, " ({detail})")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

fn check(call: &'static str, rc: i32) -> Result<i32, Error> {
    if rc < 0 {
        return Err(Error {
            call,
            errno: -rc,
            detail: None,
        });
    }
    Ok(rc)
}

fn c_string(call: &'static str, value: &str) -> Result<CString, Error> {
    CString::new(value).map_err(|_| Error::invalid(call, format!("NUL byte in {value:?}")))
}

fn c_path(call: &'static str, path: &Path) -> Result<CString, Error> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::invalid(call, format!("NUL byte in {}", path.display())))
}

/// A NULL-terminated pointer array over `strings`, padded to the length
/// libkrun reads. The pointers are only valid while `strings` is alive.
fn pointer_array(strings: &[CString]) -> Vec<*const c_char> {
    let mut pointers = vec![std::ptr::null(); KRUN_MAX_ARGS.max(strings.len() + 1)];
    for (slot, string) in pointers.iter_mut().zip(strings) {
        *slot = string.as_ptr();
    }
    pointers
}

/// Configures a VM from `config`, boots it, and runs it on the calling thread
/// until the guest stops.
///
/// On success this never returns: libkrun ends the process when the guest
/// stops. It returns only if configuration or boot fails.
pub fn enter(config: VmConfig) -> Result<Infallible, Error> {
    if config.disks.is_empty() {
        return Err(Error::invalid("configure", "a VM needs at least one disk"));
    }
    if config.init.args.len() >= KRUN_MAX_ARGS || config.init.env.len() + 1 >= KRUN_MAX_ARGS {
        return Err(Error::invalid("configure", "too many init arguments"));
    }
    // Everything on the kernel command line is split on spaces and quotes by
    // the guest kernel, so reject values that would change its meaning.
    for value in config
        .init
        .args
        .iter()
        .chain(&config.init.env)
        .chain([&config.init.path, &config.root.device, &config.root.fstype])
        .chain(&config.root.options)
    {
        if value.is_empty() || value.contains(['"', ' ', '\n', '\t']) {
            return Err(Error::invalid(
                "configure",
                format!("{value:?} cannot be passed on the kernel command line"),
            ));
        }
    }

    // SAFETY: every call below passes pointers to NUL-terminated strings or
    // arrays that outlive the call. libkrun copies what it keeps.
    unsafe {
        check(
            "krun_set_log_level",
            ffi::krun_set_log_level(config.log_level as u32),
        )?;
        let ctx = check("krun_create_ctx", ffi::krun_create_ctx())? as u32;

        let result = configure_and_start(ctx, config);
        // Only reached when something failed. The context is unused.
        ffi::krun_free_ctx(ctx);
        result
    }
}

/// # Safety
///
/// `ctx` must be a context returned by `krun_create_ctx` that has not been
/// started or freed.
unsafe fn configure_and_start(ctx: u32, config: VmConfig) -> Result<Infallible, Error> {
    unsafe {
        check(
            "krun_set_vm_config",
            ffi::krun_set_vm_config(ctx, config.vcpus, config.memory_mib),
        )?;

        for disk in &config.disks {
            let id = c_string("krun_add_disk2", &disk.id)?;
            let path = c_path("krun_add_disk2", &disk.path)?;
            check(
                "krun_add_disk2",
                ffi::krun_add_disk2(
                    ctx,
                    id.as_ptr(),
                    path.as_ptr(),
                    ffi::KRUN_DISK_FORMAT_RAW,
                    disk.read_only,
                ),
            )?;
        }

        // The kernel first boots a tiny virtual root that holds only
        // libkrun's own init. That init mounts this device, moves into it,
        // and then runs ours.
        let device = c_string("krun_set_root_disk_remount", &config.root.device)?;
        let fstype = c_string("krun_set_root_disk_remount", &config.root.fstype)?;
        let options = config
            .root
            .options
            .as_deref()
            .map(|o| c_string("krun_set_root_disk_remount", o))
            .transpose()?;
        check(
            "krun_set_root_disk_remount",
            ffi::krun_set_root_disk_remount(
                ctx,
                device.as_ptr(),
                fstype.as_ptr(),
                options.as_ref().map_or(std::ptr::null(), |o| o.as_ptr()),
            ),
        )?;

        // Adding any network device turns off TSI, libkrun's mode that
        // proxies guest sockets from inside the VMM. With no device at all,
        // the explicit vsock below keeps it off too.
        if let Some(net) = config.net {
            let mut mac = net.mac;
            let fd: c_int = net.socket.into_raw_fd();
            // No offload features: the guest computes and checks its own
            // checksums, which is what a userspace stack on the other end
            // expects. No flags: the agent configures the interface.
            check(
                "krun_add_net_unixstream",
                ffi::krun_add_net_unixstream(ctx, std::ptr::null(), fd, mac.as_mut_ptr(), 0, 0),
            )?;
        }

        // One vsock device with socket hijacking off, and only the listed
        // ports mapped.
        check(
            "krun_disable_implicit_vsock",
            ffi::krun_disable_implicit_vsock(ctx),
        )?;
        check("krun_add_vsock", ffi::krun_add_vsock(ctx, 0))?;
        for port in &config.vsock_ports {
            let path = c_path("krun_add_vsock_port2", &port.socket_path)?;
            check(
                "krun_add_vsock_port2",
                ffi::krun_add_vsock_port2(ctx, port.port, path.as_ptr(), false),
            )?;
        }

        let console = c_path("krun_set_console_output", &config.console_log)?;
        check(
            "krun_set_console_output",
            ffi::krun_set_console_output(ctx, console.as_ptr()),
        )?;

        // Passing NULL for the environment would copy this process's own
        // environment into the guest, so an explicit list is always given.
        // KRUN_INIT_PID1 makes libkrun's init exec ours in place instead of
        // forking it, so ours is PID 1.
        let init_path = c_string("krun_set_exec", &config.init.path)?;
        let args = config
            .init
            .args
            .iter()
            .map(|a| c_string("krun_set_exec", a))
            .collect::<Result<Vec<_>, _>>()?;
        let mut env = vec![c_string("krun_set_exec", "KRUN_INIT_PID1=1")?];
        for entry in &config.init.env {
            env.push(c_string("krun_set_exec", entry)?);
        }
        let argv = pointer_array(&args);
        let envp = pointer_array(&env);
        check(
            "krun_set_exec",
            ffi::krun_set_exec(ctx, init_path.as_ptr(), argv.as_ptr(), envp.as_ptr()),
        )?;

        let rc = ffi::krun_start_enter(ctx);
        // Reaching this line means the VM never started.
        Err(Error {
            call: "krun_start_enter",
            errno: if rc < 0 { -rc } else { libc::EIO },
            detail: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_array_is_padded_and_terminated() {
        let strings = [CString::new("a").unwrap(), CString::new("b").unwrap()];
        let pointers = pointer_array(&strings);
        assert_eq!(pointers.len(), KRUN_MAX_ARGS);
        assert_eq!(pointers[0], strings[0].as_ptr());
        assert_eq!(pointers[1], strings[1].as_ptr());
        assert!(pointers[2..].iter().all(|p| p.is_null()));
    }

    #[test]
    fn error_names_the_call_and_the_reason() {
        let err = check("krun_add_disk2", -libc::ENOENT).unwrap_err();
        let text = err.to_string();
        assert!(text.starts_with("krun_add_disk2 failed: "), "{text}");
        assert!(text.contains("No such file"), "{text}");
    }
}
