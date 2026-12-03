//! Boots one microVM through libkrun. This is the only crate that links it.
//!
//! Written against libkrun 2's C API, `include/libkrun.h` on its main
//! branch at the commit `scripts/build-vmm.sh` pins, with libkrunfw 6 for
//! the guest kernel. Version 2 builds a VM from objects: a payload, which
//! is the kernel and its command line, devices gathered in a device
//! manager, and a builder that takes both and makes the VM.
//!
//! There are two things to use. Describe a VM with [`VmConfig`], then call
//! [`enter`]. `krun_vmm_run` takes over the calling process and ends it
//! with `_exit` when the guest stops, so `enter` never returns on success
//! and no destructor or `atexit` handler in the process runs afterwards.
//! That is why one process hosts exactly one VM.
//!
//! The guest kernel mounts the root device itself and starts the program
//! [`Init`] names as PID 1. libkrun's own init, which would need a virtiofs
//! root of its own, is not used. No libkrun type crosses this crate's
//! boundary.
//!
//! On Windows libkrun runs the VM on the Windows Hypervisor Platform. Its C
//! API there takes handles where it takes descriptors on Unix, and it has
//! no call that takes a connected socket for the network, so the network
//! link is a socket path the VMM connects to: [`NetLink::Path`].

use std::convert::Infallible;
use std::ffi::{c_char, c_void};
use std::fmt;
use std::fs::OpenOptions;
#[cfg(unix)]
use std::os::fd::{IntoRawFd, OwnedFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, IntoRawHandle};
use std::path::{Path, PathBuf};

mod ffi {
    #[cfg(unix)]
    use std::ffi::c_int;
    use std::ffi::{c_char, c_void};

    pub type Handle = *mut c_void;
    /// What the API takes for an open file: a descriptor on Unix, where a
    /// negative one is none, and a HANDLE on Windows, where null is none.
    #[cfg(unix)]
    pub type RawIo = c_int;
    #[cfg(windows)]
    pub type RawIo = *mut c_void;
    #[cfg(unix)]
    pub const NO_IO: RawIo = -1;
    #[cfg(windows)]
    pub const NO_IO: RawIo = std::ptr::null_mut();
    pub type KrunResult = u64;
    pub const KRUN_RESULT_SUCCESS: KrunResult = 0;
    pub const KRUN_DISK_FORMAT_RAW: u32 = 0;
    pub const KRUN_LOG_STYLE_NEVER: u32 = 2;
    pub const KRUN_LOG_OPTIONS_NO_ENV: u32 = 1;
    pub const KRUN_PUSH_STR_TYPE_TAG: u32 = 16777228;
    /// The guest's vsock address. Any value from 3 up is a guest's.
    pub const GUEST_CID: u64 = 3;

    /// Not NUL-terminated: libkrun reads `len` bytes, which must be UTF-8.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KrunStr {
        pub data: *const c_char,
        pub len: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KrunBytes {
        pub data: *const u8,
        pub len: usize,
    }

    #[repr(C)]
    pub struct KrunTermSize {
        pub cols: u16,
        pub rows: u16,
    }

    /// A borrowed object made of a vtable and its data, for callbacks.
    #[repr(C)]
    pub struct KrunVtableHandle {
        pub type_tag: u32,
        pub metadata: u32,
        pub vtable_ptr: *const c_void,
        pub user_data: *const c_void,
    }

    #[repr(C)]
    pub struct KrunPushStrVtable {
        /// Method slots after `drop`: one, `push`.
        pub num_slots: u16,
        pub reserved1: u16,
        pub reserved2: u32,
        pub drop: Option<unsafe extern "C" fn(*mut c_void)>,
        pub push: unsafe extern "C" fn(*mut c_void, KrunStr) -> bool,
    }

    // Signatures copied from include/libkrun.h at the pinned commit. A
    // function that makes an object returns NULL when it fails, and one
    // that returns a KrunResult returns something other than success. Both
    // then leave an error object in `err_out`.
    unsafe extern "C" {
        pub fn krun_init_log(
            target: RawIo,
            level: u32,
            style: u32,
            options: u32,
            err_out: *mut Handle,
        ) -> KrunResult;

        pub fn krun_error_message(handle: Handle, writer: *const KrunVtableHandle);
        pub fn krun_error_destroy(handle: Handle);
        pub fn krun_result_message(r: KrunResult) -> KrunStr;

        pub fn krun_payload_load_krunfw(err_out: *mut Handle) -> Handle;
        pub fn krun_payload_append_cmdline(handle: Handle, extra: KrunStr);

        pub fn krun_mmio_device_manager_new() -> Handle;
        /// Takes `device`.
        pub fn krun_mmio_device_manager_add(handle: Handle, device: Handle);

        pub fn krun_block_device_new(
            id: KrunStr,
            disk_image_path: KrunStr,
            format: u32,
            err_out: *mut Handle,
        ) -> Handle;
        pub fn krun_block_device_set_read_only(handle: Handle, read_only: bool);

        /// Takes `fd`.
        #[cfg(unix)]
        pub fn krun_net_device_new_unixstream_fd(
            id: KrunStr,
            fd: c_int,
            mac: KrunBytes,
            features: u32,
            flags: u32,
            err_out: *mut Handle,
        ) -> Handle;
        /// The VMM connects to `path` when it builds the device.
        pub fn krun_net_device_new_unixstream_path(
            id: KrunStr,
            path: KrunStr,
            mac: KrunBytes,
            features: u32,
            flags: u32,
            err_out: *mut Handle,
        ) -> Handle;

        pub fn krun_vsock_device_new(cid: u64, tsi_features: u32, err_out: *mut Handle) -> Handle;
        pub fn krun_vsock_device_add_unix_port(
            handle: Handle,
            port: u32,
            path: KrunStr,
            listen: bool,
        );

        pub fn krun_console_device_builder() -> Handle;
        /// Borrows both until the VM ends. [`NO_IO`] is none.
        pub fn krun_console_builder_add_inout_port(
            handle: Handle,
            name: KrunStr,
            input_fd: RawIo,
            output_fd: RawIo,
            term_size: *const KrunTermSize,
            result: *mut u32,
            err_out: *mut Handle,
        ) -> KrunResult;
        pub fn krun_console_builder_build(handle: Handle, err_out: *mut Handle) -> Handle;

        pub fn krun_vmm_builder_new() -> Handle;
        pub fn krun_vmm_builder_vcpus(
            handle: *mut Handle,
            count: u8,
            err_out: *mut Handle,
        ) -> KrunResult;
        pub fn krun_vmm_builder_ram_mib(
            handle: *mut Handle,
            mib: u32,
            err_out: *mut Handle,
        ) -> KrunResult;
        /// Takes `payload`.
        pub fn krun_vmm_builder_payload(handle: *mut Handle, payload: Handle);
        /// Takes `devices`.
        pub fn krun_vmm_builder_devices(handle: *mut Handle, devices: Handle);
        pub fn krun_vmm_builder_build(handle: *mut Handle, err_out: *mut Handle) -> Handle;
        pub fn krun_vmm_run(handle: Handle);
    }
}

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

/// The block device the guest kernel mounts, read-only, as its root.
#[derive(Clone, Debug)]
pub struct RootDisk {
    /// Guest device path, for example `/dev/vda`.
    pub device: String,
    pub fstype: String,
}

/// The program the kernel starts as PID 1 from the root disk.
#[derive(Clone, Debug)]
pub struct Init {
    /// Path inside the root disk.
    pub path: String,
    /// `KEY=VALUE` entries. These travel on the kernel command line, and
    /// the kernel hands them to init as its environment. Init gets no
    /// arguments: on x86-64 libkrun puts the devices at the end of the
    /// command line, where arguments would have to go.
    pub env: Vec<String>,
}

/// A virtio-net device backed by a Unix stream socket. Each Ethernet frame
/// on the socket is prefixed with its length as a big-endian `u32`.
#[derive(Debug)]
pub struct NetDevice {
    pub link: NetLink,
    pub mac: [u8; 6],
}

/// The socket a [`NetDevice`] sends its frames over.
#[derive(Debug)]
pub enum NetLink {
    /// The VMM's end of a connected pair. libkrun takes ownership.
    #[cfg(unix)]
    Socket(OwnedFd),
    /// A listening Unix socket the VMM connects to while the VM is built.
    /// The only kind there is on Windows, whose libkrun takes no socket.
    Path(PathBuf),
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
    /// Where the guest's console, kernel messages and what init writes,
    /// goes. Guest stdin is not connected.
    pub console: Console,
    pub log_level: LogLevel,
}

/// Where the guest's console goes.
#[derive(Debug)]
pub enum Console {
    /// A file or a named pipe, opened for writing when the VM is built.
    Path(PathBuf),
    /// The write end of a pipe this process made. Windows has no named pipe
    /// a path can open the way Unix does, so there the VM process reads the
    /// console itself.
    #[cfg(windows)]
    Handle(std::os::windows::io::OwnedHandle),
}

/// A libkrun call that failed.
#[derive(Debug)]
pub struct Error {
    call: &'static str,
    message: String,
    detail: Option<String>,
}

impl Error {
    /// Whether the message already says what to do about it. When it does
    /// not, the only other account is the one libkrun printed.
    pub fn explains_itself(&self) -> bool {
        self.detail.is_some()
    }

    fn invalid(call: &'static str, detail: impl Into<String>) -> Self {
        Error {
            call,
            message: "invalid argument".to_owned(),
            detail: Some(detail.into()),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed: {}", self.call, self.message)?;
        if let Some(detail) = &self.detail {
            write!(f, " ({detail})")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

unsafe extern "C" fn push_to_string(data: *mut c_void, s: ffi::KrunStr) -> bool {
    // SAFETY: `data` is the String that `error_text` passed, and `s` is
    // valid for the call.
    unsafe {
        let text = &mut *data.cast::<String>();
        if !s.data.is_null() {
            let bytes = std::slice::from_raw_parts(s.data.cast::<u8>(), s.len);
            text.push_str(&String::from_utf8_lossy(bytes));
        }
    }
    true
}

/// The message of a libkrun error object, which this frees.
///
/// # Safety
///
/// `handle` is an error object libkrun returned, or null.
unsafe fn error_text(handle: ffi::Handle) -> Option<String> {
    if handle.is_null() {
        return None;
    }
    let mut text = String::new();
    let vtable = ffi::KrunPushStrVtable {
        num_slots: 1,
        reserved1: 0,
        reserved2: 0,
        drop: None,
        push: push_to_string,
    };
    let writer = ffi::KrunVtableHandle {
        type_tag: ffi::KRUN_PUSH_STR_TYPE_TAG,
        metadata: 0,
        vtable_ptr: (&raw const vtable).cast(),
        user_data: (&raw mut text).cast(),
    };
    // SAFETY: the writer, its vtable and the String outlive the call, and
    // libkrun only borrows them.
    unsafe {
        ffi::krun_error_message(handle, &writer);
        ffi::krun_error_destroy(handle);
    }
    Some(text)
}

/// The text libkrun gives a result code.
fn result_text(result: ffi::KrunResult) -> String {
    // SAFETY: libkrun returns a static string for any code.
    let s = unsafe { ffi::krun_result_message(result) };
    if s.data.is_null() {
        return format!("error {result:#x}");
    }
    // SAFETY: the string is valid for `len` bytes and lives as long as
    // the library.
    let bytes = unsafe { std::slice::from_raw_parts(s.data.cast::<u8>(), s.len) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// Turns a KrunResult and its error object into a Result.
///
/// # Safety
///
/// `err` is what the call left in its `err_out`.
unsafe fn check(
    call: &'static str,
    result: ffi::KrunResult,
    err: ffi::Handle,
) -> Result<(), Error> {
    if result == ffi::KRUN_RESULT_SUCCESS {
        return Ok(());
    }
    // SAFETY: as the caller promised.
    let message = unsafe { error_text(err) }.unwrap_or_else(|| result_text(result));
    Err(Error {
        call,
        message,
        detail: None,
    })
}

/// Turns an object a call made, and its error object, into a Result.
///
/// # Safety
///
/// `err` is what the call left in its `err_out`.
unsafe fn made(
    call: &'static str,
    handle: ffi::Handle,
    err: ffi::Handle,
) -> Result<ffi::Handle, Error> {
    if !handle.is_null() {
        return Ok(handle);
    }
    // SAFETY: as the caller promised.
    let message = unsafe { error_text(err) }.unwrap_or_else(|| "it returned nothing".to_owned());
    Err(Error {
        call,
        message,
        detail: None,
    })
}

/// A borrowed KrunStr over `s`, valid while `s` is.
fn kstr(s: &str) -> ffi::KrunStr {
    ffi::KrunStr {
        data: s.as_ptr().cast::<c_char>(),
        len: s.len(),
    }
}

/// A path as a KrunStr, which has to be UTF-8.
fn path_str<'a>(call: &'static str, path: &'a Path) -> Result<&'a str, Error> {
    path.to_str()
        .ok_or_else(|| Error::invalid(call, format!("{} is not UTF-8", path.display())))
}

/// Configures a VM from `config`, boots it, and runs it on the calling thread
/// until the guest stops.
///
/// On success this never returns: libkrun ends the process when the guest
/// stops. It returns only if configuration or boot fails. The objects made
/// on the way are not freed then: the caller is about to exit, and libkrun
/// owns some of them once they are handed on.
pub fn enter(config: VmConfig) -> Result<Infallible, Error> {
    validate(&config)?;
    check_hypervisor()?;
    // SAFETY: every call passes objects libkrun made and has not taken,
    // and strings and buffers that outlive the call.
    unsafe {
        let mut err: ffi::Handle = std::ptr::null_mut();
        let level = config.log_level as u32;
        #[cfg(unix)]
        let stderr = libc::STDERR_FILENO;
        #[cfg(windows)]
        let stderr = std::io::stderr().as_raw_handle();
        check(
            "krun_init_log",
            ffi::krun_init_log(
                stderr,
                level,
                ffi::KRUN_LOG_STYLE_NEVER,
                ffi::KRUN_LOG_OPTIONS_NO_ENV,
                &mut err,
            ),
            err,
        )?;
        let vmm = build(config)?;
        ffi::krun_vmm_run(vmm);
    }
    // krun_vmm_run returns only when its event loop failed, which it
    // logged.
    Err(Error {
        call: "krun_vmm_run",
        message: "the VM's event loop stopped".to_owned(),
        detail: None,
    })
}

/// # Safety
///
/// libkrun's logging is set up.
unsafe fn build(config: VmConfig) -> Result<ffi::Handle, Error> {
    let mut err: ffi::Handle = std::ptr::null_mut();
    unsafe {
        let payload = ffi::krun_payload_load_krunfw(&mut err);
        let payload = made("krun_payload_load_krunfw", payload, err).map_err(|mut e| {
            e.detail = Some(
                "libkrun could not load libkrunfw 6, the library that holds the guest \
                 kernel. Is it installed beside libkrun?"
                    .to_owned(),
            );
            e
        })?;
        let cmdline = kernel_cmdline(&config);
        ffi::krun_payload_append_cmdline(payload, kstr(&cmdline));

        let devices = ffi::krun_mmio_device_manager_new();

        // The console comes first, so it is hvc0, the console the kernel
        // command line names.
        let console_file = match config.console {
            Console::Path(path) => {
                OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .map_err(|e| Error {
                        call: "opening the console log",
                        message: e.to_string(),
                        detail: Some(path.display().to_string()),
                    })?
            }
            #[cfg(windows)]
            Console::Handle(handle) => std::fs::File::from(handle),
        };
        // libkrun borrows it until the process ends.
        #[cfg(unix)]
        let console_fd: ffi::RawIo = console_file.into_raw_fd();
        #[cfg(windows)]
        let console_fd: ffi::RawIo = console_file.into_raw_handle();
        let console = ffi::krun_console_device_builder();
        let size = ffi::KrunTermSize { cols: 80, rows: 24 };
        let mut port = 0u32;
        check(
            "krun_console_builder_add_inout_port",
            ffi::krun_console_builder_add_inout_port(
                console,
                kstr("console"),
                ffi::NO_IO,
                console_fd,
                &size,
                &mut port,
                &mut err,
            ),
            err,
        )?;
        let console = ffi::krun_console_builder_build(console, &mut err);
        let console = made("krun_console_builder_build", console, err)?;
        ffi::krun_mmio_device_manager_add(devices, console);

        for disk in &config.disks {
            let path = path_str("krun_block_device_new", &disk.path)?;
            let block = ffi::krun_block_device_new(
                kstr(&disk.id),
                kstr(path),
                ffi::KRUN_DISK_FORMAT_RAW,
                &mut err,
            );
            let block = made("krun_block_device_new", block, err)?;
            ffi::krun_block_device_set_read_only(block, disk.read_only);
            ffi::krun_mmio_device_manager_add(devices, block);
        }

        if let Some(net) = config.net {
            // No offload features: the guest computes and checks its own
            // checksums, which is what a userspace stack on the other end
            // expects. No flags: the agent configures the interface.
            let mac = ffi::KrunBytes {
                data: net.mac.as_ptr(),
                len: net.mac.len(),
            };
            let device = match net.link {
                #[cfg(unix)]
                NetLink::Socket(socket) => {
                    let fd = socket.into_raw_fd();
                    let device = ffi::krun_net_device_new_unixstream_fd(
                        kstr("net"),
                        fd,
                        mac,
                        0,
                        0,
                        &mut err,
                    );
                    made("krun_net_device_new_unixstream_fd", device, err)?
                }
                NetLink::Path(path) => {
                    let call = "krun_net_device_new_unixstream_path";
                    let path = path_str(call, &path)?;
                    let device = ffi::krun_net_device_new_unixstream_path(
                        kstr("net"),
                        kstr(path),
                        mac,
                        0,
                        0,
                        &mut err,
                    );
                    made(call, device, err)?
                }
            };
            ffi::krun_mmio_device_manager_add(devices, device);
        }

        // One vsock device with no TSI, the mode that proxies guest sockets
        // through the VMM, and only the listed ports mapped.
        let vsock = ffi::krun_vsock_device_new(ffi::GUEST_CID, 0, &mut err);
        let vsock = made("krun_vsock_device_new", vsock, err)?;
        for port in &config.vsock_ports {
            let path = path_str("krun_vsock_device_add_unix_port", &port.socket_path)?;
            ffi::krun_vsock_device_add_unix_port(vsock, port.port, kstr(path), false);
        }
        ffi::krun_mmio_device_manager_add(devices, vsock);

        let mut builder = ffi::krun_vmm_builder_new();
        check(
            "krun_vmm_builder_vcpus",
            ffi::krun_vmm_builder_vcpus(&mut builder, config.vcpus, &mut err),
            err,
        )?;
        check(
            "krun_vmm_builder_ram_mib",
            ffi::krun_vmm_builder_ram_mib(&mut builder, config.memory_mib, &mut err),
            err,
        )?;
        ffi::krun_vmm_builder_payload(&mut builder, payload);
        ffi::krun_vmm_builder_devices(&mut builder, devices);
        let vmm = ffi::krun_vmm_builder_build(&mut builder, &mut err);
        made("krun_vmm_builder_build", vmm, err)
    }
}

/// What enclo adds to libkrun's kernel command line: the root device and
/// its init, then init's environment.
fn kernel_cmdline(config: &VmConfig) -> String {
    let mut line = format!(
        "root={} rootfstype={} ro init={}",
        config.root.device, config.root.fstype, config.init.path
    );
    for entry in &config.init.env {
        line.push(' ');
        line.push_str(entry);
    }
    line
}

/// How many bytes of the kernel command line init's environment may take,
/// and how many entries it may have.
///
/// The guest kernel reads 2048 bytes of command line. libkrun's own text
/// and, on x86-64, one entry for every device come first, so what is left
/// is about 1400 bytes there. libkrun panics, which aborts the process,
/// when the line does not fit. The kernel also gives up above 32
/// variables. Anything bigger belongs in the agent's configure message.
const INIT_CMDLINE_BYTES: usize = 1024;
const INIT_MAX_ENTRIES: usize = 16;

/// On x86-64, libkrun puts the devices at 3328 MiB, and guest memory up to
/// that size goes below them. It places that memory after the kernel image,
/// though, so the last few dozen MiB of a size just under 3328 land on top of
/// the devices. No device answers and the guest reboots without printing a
/// line. Measured with libkrun 1.19.8 and libkrunfw 5.6.4: 3289 MiB boots,
/// 3290 to 3328 do not, 3329 does. The margin below allows for a larger
/// kernel image.
const X86_64_DEVICE_WINDOW_MIB: u32 = 3328;
const X86_64_DEVICE_WINDOW_MARGIN_MIB: u32 = 256;

fn memory_fits(memory_mib: u32, x86_64: bool) -> bool {
    let unusable =
        (X86_64_DEVICE_WINDOW_MIB - X86_64_DEVICE_WINDOW_MARGIN_MIB + 1)..=X86_64_DEVICE_WINDOW_MIB;
    !(x86_64 && unusable.contains(&memory_mib))
}

/// Refuses a configuration that libkrun would accept and then fail on in a
/// way that is hard to read.
fn validate(config: &VmConfig) -> Result<(), Error> {
    if config.disks.is_empty() {
        return Err(Error::invalid("configure", "a VM needs at least one disk"));
    }
    if !memory_fits(config.memory_mib, cfg!(target_arch = "x86_64")) {
        return Err(Error::invalid(
            "configure",
            format!(
                "{} MiB of memory is refused on x86-64: a size just under {} MiB puts guest \
                 memory over the devices, and {} to {} MiB is kept clear as a margin. Use {} \
                 MiB or less, or {} MiB and up",
                config.memory_mib,
                X86_64_DEVICE_WINDOW_MIB,
                X86_64_DEVICE_WINDOW_MIB - X86_64_DEVICE_WINDOW_MARGIN_MIB + 1,
                X86_64_DEVICE_WINDOW_MIB,
                X86_64_DEVICE_WINDOW_MIB - X86_64_DEVICE_WINDOW_MARGIN_MIB,
                X86_64_DEVICE_WINDOW_MIB + 1,
            ),
        ));
    }

    let env = &config.init.env;
    if env.len() > INIT_MAX_ENTRIES {
        return Err(Error::invalid(
            "configure",
            format!("init takes at most {INIT_MAX_ENTRIES} variables"),
        ));
    }
    // Each entry costs its bytes and a separator.
    let init_bytes: usize = env.iter().map(|v| v.len() + 1).sum();
    if init_bytes > INIT_CMDLINE_BYTES {
        return Err(Error::invalid(
            "configure",
            format!(
                "init's environment takes {init_bytes} bytes of the kernel command line, and \
                 {INIT_CMDLINE_BYTES} is the most that fits"
            ),
        ));
    }
    // Everything on the kernel command line is split on spaces and quotes by
    // the guest kernel, and libkrun refuses anything that is not printable
    // ASCII, so reject values that would change its meaning or end the
    // process. An environment entry without `=` would reach init as an
    // argument instead.
    for entry in env {
        if !entry.contains('=') || entry.starts_with('=') {
            return Err(Error::invalid(
                "configure",
                format!("{entry:?} is not a KEY=VALUE entry"),
            ));
        }
    }
    for value in env
        .iter()
        .chain([&config.init.path, &config.root.device, &config.root.fstype])
    {
        let plain = value.bytes().all(|b| b.is_ascii_graphic() && b != b'"');
        if value.is_empty() || !plain {
            return Err(Error::invalid(
                "configure",
                format!("{value:?} cannot be passed on the kernel command line"),
            ));
        }
    }
    Ok(())
}

/// Checks that this process may create a VM, where that can be known before
/// libkrun is asked to.
///
/// On Linux, libkrun panics when it cannot open `/dev/kvm`, and a panic
/// inside its C entry point aborts the process. Opening the device first
/// turns that into an error that says what is wrong.
fn check_hypervisor() -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    if let Err(err) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
    {
        return Err(Error {
            call: "opening /dev/kvm",
            message: err.to_string(),
            detail: Some(
                "KVM is missing on this host, or this user may not use it, which on \
                 most distributions takes membership of the kvm group"
                    .to_owned(),
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(memory_mib: u32, env: Vec<String>) -> VmConfig {
        VmConfig {
            vcpus: 1,
            memory_mib,
            disks: vec![Disk {
                id: "system".to_owned(),
                path: "/nonexistent/system.erofs".into(),
                read_only: true,
            }],
            root: RootDisk {
                device: "/dev/vda".to_owned(),
                fstype: "erofs".to_owned(),
            },
            init: Init {
                path: "/enclo-agent".to_owned(),
                env,
            },
            net: None,
            vsock_ports: Vec::new(),
            console: Console::Path("console.log".into()),
            log_level: LogLevel::Off,
        }
    }

    #[test]
    fn a_plain_configuration_is_valid() {
        validate(&config(1024, vec!["MODE=test".to_owned()])).unwrap();
    }

    #[test]
    fn the_command_line_names_the_root_and_init_then_the_environment() {
        let line = kernel_cmdline(&config(1024, vec!["A=1".to_owned(), "B=2".to_owned()]));
        assert_eq!(
            line,
            "root=/dev/vda rootfstype=erofs ro init=/enclo-agent A=1 B=2"
        );
    }

    #[test]
    fn memory_just_under_the_x86_64_device_window_is_refused() {
        // Measured: 3289 MiB boots, 3290 to 3328 do not, 3329 does.
        for mib in [64, 1024, 3072, 3329, 4096, 16384] {
            assert!(memory_fits(mib, true), "{mib}");
        }
        for mib in [3073, 3290, 3327, 3328] {
            assert!(!memory_fits(mib, true), "{mib}");
            // arm64 keeps its devices below guest memory.
            assert!(memory_fits(mib, false), "{mib}");
        }
    }

    #[test]
    fn init_cannot_outgrow_the_kernel_command_line() {
        let long = vec![format!("A={}", "x".repeat(INIT_CMDLINE_BYTES))];
        let err = validate(&config(1024, long)).unwrap_err();
        assert!(err.to_string().contains("kernel command line"), "{err}");

        let many = vec!["A=1".to_owned(); INIT_MAX_ENTRIES + 1];
        let err = validate(&config(1024, many)).unwrap_err();
        assert!(err.to_string().contains("at most"), "{err}");
    }

    #[test]
    fn an_entry_without_a_value_is_refused() {
        for bad in ["word", "=1"] {
            let err = validate(&config(1024, vec![bad.to_owned()])).unwrap_err();
            assert!(err.to_string().contains("KEY=VALUE"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn values_the_kernel_would_split_or_libkrun_would_refuse_are_refused() {
        for bad in [
            "A=two words",
            "A=quo\"te",
            "A=tab\there",
            "A=caf\u{e9}",
            "A=bell\u{7}",
        ] {
            let err = validate(&config(1024, vec![bad.to_owned()])).unwrap_err();
            assert!(
                err.to_string().contains("kernel command line"),
                "{bad:?}: {err}"
            );
        }
    }

    #[test]
    fn error_names_the_call_and_the_reason() {
        let err = Error::invalid("krun_block_device_new", "no such file");
        let text = err.to_string();
        assert!(text.starts_with("krun_block_device_new failed: "), "{text}");
        assert!(text.contains("no such file"), "{text}");
    }
}
