//! The agent's one session: connect, get configured, serve execs, power off.

use std::fs::{self, File};
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::time::Duration;

use enclo_proto::{
    AGENT_PORT, Body, Bye, Configure, Error as ProtoError, Frame, Hello, Network, PROTOCOL_VERSION,
    Ready, RootMount, capability, read_frame, write_frame,
};

use crate::exec::{self, Writer};
use crate::sys;

/// Where the agent assembles the workload root. `/run` is a tmpfs, because
/// the system image the agent boots from is read-only.
const RUN_DIR: &str = "/run";
const LOWER_DIR: &str = "/run/enclo/lower";
const RW_DIR: &str = "/run/enclo/rw";
const UPPER_DIR: &str = "/run/enclo/rw/upper";
const WORK_DIR: &str = "/run/enclo/rw/work";
const ROOT_DIR: &str = "/run/enclo/root";

/// Kernel filesystems the workload expects, bound from the agent's own mounts.
const BOUND: [&str; 3] = ["dev", "proc", "sys"];

/// How long the agent waits for the shim to hang up after saying bye.
const BYE_WAIT: Duration = Duration::from_secs(2);

/// Entry point. Whatever happens, the guest stops when this is done, because
/// PID 1 must never return.
pub fn run() -> ! {
    let agent_start = sys::boot_ns();
    if let Err(e) = session(agent_start) {
        eprintln!("enclo-agent: fatal: {e}");
    }
    sys::stop_guest()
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

fn send(writer: &Writer, body: Body) -> io::Result<()> {
    let mut guard = writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    write_frame(&mut *guard, &Frame::control(body))
}

fn session(agent_start: u64) -> io::Result<()> {
    let mut reader = connect()?;
    let writer: Writer = Mutex::new(reader.try_clone()?);

    send(
        &writer,
        Body::Hello(Hello {
            protocol: PROTOCOL_VERSION,
            capabilities: vec![capability::EXEC.to_owned()],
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

    let ready = match apply(&configure) {
        Ok(ready) => ready,
        Err(e) => {
            // Tell the shim why before giving up, so the failure is not only
            // in the console log.
            let message = e.to_string();
            let _ = send(&writer, Body::Error(ProtoError { message }));
            return Err(e);
        }
    };
    send(&writer, Body::Ready(ready))?;

    loop {
        let Some(frame) = read_frame(&mut reader)? else {
            // The shim went away without a poweroff. Leave the disks in the
            // best state we can.
            teardown();
            return Ok(());
        };
        match frame.body {
            Some(Body::ExecStart(start)) => {
                exec::run(&writer, frame.stream, start, ROOT_DIR)?;
                sys::reap_zombies();
            }
            Some(Body::Poweroff(_)) => {
                teardown();
                send(&writer, Body::Bye(Bye {}))?;
                wait_for_hangup(&mut reader);
                return Ok(());
            }
            other => eprintln!("enclo-agent: ignoring unexpected frame {other:?}"),
        }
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
    sys::mount(
        "tmpfs",
        RUN_DIR,
        Some("tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some("mode=0755"),
    )?;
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
    sys::mount(
        &root.upper_device,
        RW_DIR,
        Some(&root.upper_fstype),
        0,
        None,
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
    Ok(())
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

/// Stops the workload and unmounts everything so the writable disk is clean.
/// Failures are logged and skipped. A final sync happens in `stop_guest`.
fn teardown() {
    sys::kill_everything_else();
    // Give the kernel a moment to tear the processes down, then collect them
    // so they no longer pin the overlay.
    for _ in 0..50 {
        sys::reap_zombies();
        if fs::read_dir("/proc")
            .map(|dir| {
                dir.filter_map(Result::ok)
                    .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()))
                    .filter(|&pid| pid != 1 && !is_kernel_thread(pid))
                    .count()
            })
            .unwrap_or(0)
            == 0
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    for name in BOUND {
        let target = format!("{ROOT_DIR}/{name}");
        if let Err(e) = sys::umount(&target, libc::MNT_DETACH) {
            eprintln!("enclo-agent: {e}");
        }
    }
    for target in [ROOT_DIR, RW_DIR, LOWER_DIR] {
        if let Err(e) = sys::umount(target, 0) {
            eprintln!("enclo-agent: {e}");
        }
    }
}

/// Kernel threads have no command line. Userspace processes always do.
fn is_kernel_thread(pid: u32) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).map_or(true, |cmdline| cmdline.is_empty())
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
