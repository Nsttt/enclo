//! The `vm` subcommand: the process that becomes one sandbox's VM, and does
//! nothing else.
//!
//! It is started by the supervisor, never by hand. The supervisor binds the
//! agent socket, drains the console and runs the network stack, and this
//! process only hands their names and one descriptor to libkrun. So a guest
//! that breaks out of the VM lands in a process that holds no session and no
//! IP socket.
//!
//! libkrun ends this process with `_exit` when the guest stops. The guest
//! stops when the agent is told to power off, and also when the agent loses
//! its connection, which is what happens when the supervisor dies. This
//! process learns of that death through the lifeline, and has two things to
//! do then: keep the guest's console flowing so the guest can get through
//! its shutdown, and end a guest that does not. See [`watch_lifeline`] and
//! [`drain`].

use std::convert::Infallible;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use enclo_ctl::files;
use enclo_proto::AGENT_PORT;
use enclo_vmm::{Disk, Init, LogLevel, NetDevice, RootDisk, VmConfig, VsockPort};

use crate::seatbelt;
use crate::spec::Spec;
use crate::{AGENT_SOCKET, CONSOLE_PIPE, ENTER_MARK};

/// Names the descriptor of the lifeline's read end. Always set.
pub const LIFELINE_ENV: &str = "ENCLO_VM_LIFELINE_FD";
/// Names the descriptor of the VM's end of the network link. Set when the
/// spec has a network.
pub const NET_ENV: &str = "ENCLO_VM_NET_FD";

/// A locally administered address. Nothing outside the two processes of
/// this sandbox sees it.
const GUEST_MAC: [u8; 6] = [0x02, 0x45, 0x4e, 0x43, 0x4c, 0x02];

/// What this process exits with when it outlived its supervisor and the
/// guest did not stop.
const EXIT_ORPHANED: i32 = 71;

/// What `vm` says when it was not started the way the supervisor starts it.
const NOT_BY_HAND: &str = "enclo-shim vm is started by enclo-shim run or serve";

fn log_level() -> LogLevel {
    match env::var("ENCLO_KRUN_LOG").as_deref() {
        Ok("off") => LogLevel::Off,
        Ok("warn") => LogLevel::Warn,
        Ok("info") => LogLevel::Info,
        Ok("debug") => LogLevel::Debug,
        Ok("trace") => LogLevel::Trace,
        _ => LogLevel::Error,
    }
}

/// The descriptors the supervisor left open for this process.
#[derive(Debug)]
pub struct Inherited {
    lifeline: OwnedFd,
    net: Option<OwnedFd>,
}

impl Inherited {
    /// Takes the descriptors the environment names. The error is a usage
    /// error: this process was started by something other than the
    /// supervisor, and must not boot a VM that nothing looks after.
    pub fn from_env() -> Result<Inherited, String> {
        let var = |name| env::var(name).ok();
        Inherited::named(var(LIFELINE_ENV).as_deref(), var(NET_ENV).as_deref())
    }

    fn named(lifeline: Option<&str>, net: Option<&str>) -> Result<Inherited, String> {
        let Some(lifeline) = lifeline else {
            return Err(NOT_BY_HAND.to_owned());
        };
        let lifeline = descriptor(LIFELINE_ENV, lifeline, libc::S_IFIFO, "a pipe")?;
        let net = net
            .map(|net| descriptor(NET_ENV, net, libc::S_IFSOCK, "a socket"))
            .transpose()?;
        Ok(Inherited { lifeline, net })
    }
}

/// Takes over the descriptor that `value` numbers, once it is known to be
/// open and of the kind the supervisor passes under that name.
fn descriptor(
    name: &str,
    value: &str,
    kind: libc::mode_t,
    kind_name: &str,
) -> Result<OwnedFd, String> {
    let refuse = |why: &str| format!("{NOT_BY_HAND}: {name} is {value:?}, {why}");
    // The first three are the standard streams, whatever a caller says.
    let fd = match value.parse::<RawFd>() {
        Ok(fd) if fd >= 3 => fd,
        _ => return Err(refuse("which is not a descriptor it could have been given")),
    };
    // SAFETY: `stat` is a plain C struct that fstat fills in, and all-zero
    // bytes are a valid value of it.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat writes to the struct it is given and keeps no pointer.
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err(refuse("which is not open"));
    }
    if stat.st_mode & libc::S_IFMT != kind {
        return Err(refuse(&format!("which is not {kind_name}")));
    }
    // SAFETY: the descriptor is open, and the supervisor left it to this
    // process for exactly this use. Nothing else here knows its number.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Runs `orphaned` on a thread of its own once the supervisor is gone.
///
/// The supervisor holds the write end of the pipe and never writes to it, so
/// a read returns only when every copy of that end is closed, which is when
/// the supervisor has died.
fn watch_lifeline(pipe: OwnedFd, orphaned: impl FnOnce() + Send + 'static) -> io::Result<()> {
    thread::Builder::new()
        .name("lifeline".to_owned())
        .spawn(move || {
            let mut pipe = File::from(pipe);
            let mut scratch = [0u8; 16];
            loop {
                match pipe.read(&mut scratch) {
                    // Not written to. Were it ever, the bytes mean nothing.
                    Ok(n) if n > 0 => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    // The end of the pipe, or a pipe that cannot be read
                    // and so can never report it.
                    _ => break,
                }
            }
            orphaned();
        })
        .map(drop)
}

/// Opens the console pipe for reading, without ever waiting for a writer.
///
/// The supervisor reads the console. This second reader reads nothing while
/// the supervisor lives, and is there for when it dies: a pipe that has lost
/// its last reader fails every write, libkrun's console device then stops
/// taking what the guest prints, and a guest whose kernel or agent prints
/// one line on its way down never gets there. Measured on macOS with
/// libkrun 1.19.8: without this the guest hung with its disk mounted, and
/// with it the guest was gone a tenth of a second after the supervisor.
fn console_of_last_resort() -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(CONSOLE_PIPE)
}

/// Reads the console and drops what it reads, for `grace`.
///
/// This is the time an orphaned guest gets to stop by itself. The agent has
/// lost its connection and is unmounting, and libkrun ends this process when
/// the guest is down, usually within a second. A guest that is still up
/// when this returns is stuck, and nothing is left that could stop it in an
/// orderly way.
fn drain(console: &mut File, grace: Duration) {
    let deadline = Instant::now() + grace;
    let mut scratch = vec![0u8; 64 * 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        let mut pollfd = libc::pollfd {
            fd: console.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = left.as_millis().clamp(1, 1000) as i32;
        // SAFETY: `pollfd` is one valid entry and the count says so.
        if unsafe { libc::poll(&mut pollfd, 1, millis) } <= 0 {
            continue;
        }
        match console.read(&mut scratch) {
            Ok(n) if n > 0 => {}
            // Nothing to read after all, or no writer at the moment. Not a
            // reason to spin: a pipe without a writer is always readable.
            _ => thread::sleep(Duration::from_millis(10).min(left)),
        }
    }
}

/// Makes this process deaf to the signals that ask a process to stop.
///
/// They are the supervisor's to act on. A terminal sends them to both
/// processes at once, and a VM that died of one would take the guest down
/// with the disk mounted, just as the supervisor starts a clean power-off.
fn ignore_stop_signals() {
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        // SAFETY: SIG_IGN is a valid disposition and no handler is involved.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
}

/// Boots the VM described by the spec. Returns only on failure.
pub fn run(spec_path: &Path, inherited: Inherited, orphan: Duration) -> Result<Infallible> {
    let spec = Spec::load(spec_path)?;

    // Everything in the run directory is addressed by a relative name from
    // here on, as the supervisor does. That keeps the agent socket's path
    // short: Unix socket paths are limited to about a hundred bytes, and a
    // run directory can be deep.
    env::set_current_dir(&spec.run_dir)
        .with_context(|| format!("entering {}", spec.run_dir.display()))?;

    ignore_stop_signals();
    let mut console = console_of_last_resort().context("opening the guest console")?;
    watch_lifeline(inherited.lifeline, move || {
        drain(&mut console, orphan);
        // The exit below must be reached even when stderr is a pipe whose
        // reader died with the supervisor. See `say!`.
        say!(
            "enclo-shim: the supervisor is gone and the guest did not stop within {}s, so the \
             VM is ended as it is",
            orphan.as_secs()
        );
        // SAFETY: `_exit` takes no pointers. It is what libkrun itself ends
        // this process with, and nothing here needs to run first.
        unsafe { libc::_exit(EXIT_ORPHANED) }
    })
    .context("starting the lifeline thread")?;

    let net = match (&spec.network, inherited.net) {
        (Some(_), Some(socket)) => Some(NetDevice {
            socket,
            mac: GUEST_MAC,
        }),
        (None, None) => None,
        (Some(_), None) => bail!("the spec has a network and {NET_ENV} names no link for it"),
        (None, Some(_)) => bail!("{NET_ENV} names a link and the spec has no network"),
    };

    // From here on the process is held to its profile on macOS, and does
    // not boot when the profile does not apply. See `seatbelt.rs`.
    let confined = seatbelt::confine(&spec)?;
    // For `enclo doctor`. A record that cannot be written costs the report
    // one line and is no reason not to boot.
    if let Ok(record) = serde_json::to_vec(&confined) {
        let _ = fs::write(files::CONFINEMENT, record);
    }

    let config = VmConfig {
        vcpus: spec.vcpus,
        memory_mib: spec.memory_mib,
        // The order fixes the guest's device names: vda, vdb, vdc.
        disks: vec![
            Disk {
                id: "system".to_owned(),
                path: spec.system_image.clone(),
                read_only: true,
            },
            Disk {
                id: "root".to_owned(),
                path: spec.root_image.clone(),
                read_only: true,
            },
            Disk {
                id: "writable".to_owned(),
                path: spec.writable_disk.clone(),
                read_only: false,
            },
        ],
        root: RootDisk {
            device: "/dev/vda".to_owned(),
            fstype: "erofs".to_owned(),
            // The device is read-only, and the kernel refuses to mount a
            // read-only device unless the mount is too.
            options: Some("ro".to_owned()),
        },
        init: Init {
            path: "/enclo-agent".to_owned(),
            args: Vec::new(),
            env: Vec::new(),
        },
        net,
        // libkrun connects to the socket when the guest first dials the
        // port. The supervisor is listening on it already.
        vsock_ports: vec![VsockPort {
            port: AGENT_PORT,
            socket_path: AGENT_SOCKET.into(),
        }],
        // The supervisor made this pipe and drains it.
        console_log: CONSOLE_PIPE.into(),
        log_level: log_level(),
    };

    // For the report's boot figures, which the supervisor writes: it cannot
    // see the moment this process hands itself to libkrun. A mark that
    // cannot be written costs one figure and is no reason not to boot.
    if let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) {
        let _ = fs::write(ENTER_MARK, now.as_nanos().to_string());
    }
    let err = match enclo_vmm::enter(config) {
        Ok(never) => match never {},
        Err(err) => err,
    };
    let hint = if err.explains_itself() {
        ""
    } else if cfg!(target_os = "macos") {
        ". On macOS this is what an unsigned binary looks like: Hypervisor.framework \
         refuses to create a VM without the hypervisor entitlement. \
         Run scripts/sign-macos.sh on this binary"
    } else {
        // libkrun returns a number and prints its reason, so point at that.
        ". libkrun's own messages are above, and ENCLO_KRUN_LOG=debug shows more of them"
    };
    Err(anyhow::Error::new(err).context(format!("the VM did not start{hint}")))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::channel;

    use super::*;
    use crate::session::pipe;

    #[test]
    fn vm_refuses_to_start_without_a_lifeline() {
        let err = Inherited::named(None, None).unwrap_err();
        assert_eq!(err, "enclo-shim vm is started by enclo-shim run or serve");
        // A link for the network is not a lifeline.
        let (socket, _peer) = UnixStream::pair().unwrap();
        let socket = OwnedFd::from(socket).into_raw_fd().to_string();
        let err = Inherited::named(None, Some(&socket)).unwrap_err();
        assert_eq!(err, "enclo-shim vm is started by enclo-shim run or serve");
    }

    #[test]
    fn vm_takes_only_descriptors_of_the_kind_the_supervisor_passes() {
        for bad in ["", "abc", "-1", "0", "2", "3x"] {
            let err = Inherited::named(Some(bad), None).unwrap_err();
            assert!(
                err.contains("is not a descriptor it could have been"),
                "{err}"
            );
            assert!(err.starts_with(NOT_BY_HAND), "{err}");
        }
        // A number nothing is open under.
        let err = Inherited::named(Some("1000000"), None).unwrap_err();
        assert!(
            err.contains("ENCLO_VM_LIFELINE_FD is \"1000000\", which is not open"),
            "{err}"
        );

        // A socket where the pipe belongs, and a pipe where the socket does.
        let (socket, _peer) = UnixStream::pair().unwrap();
        let socket = OwnedFd::from(socket);
        let number = socket.as_raw_fd().to_string();
        let err = Inherited::named(Some(&number), None).unwrap_err();
        assert!(err.contains("which is not a pipe"), "{err}");
        let (read, _write) = pipe().unwrap();
        let lifeline = read.into_raw_fd().to_string();
        let (other, _other_write) = pipe().unwrap();
        let wrong = other.as_raw_fd().to_string();
        let err = Inherited::named(Some(&lifeline), Some(&wrong)).unwrap_err();
        assert!(
            err.contains("ENCLO_VM_NET_FD") && err.contains("which is not a socket"),
            "{err}"
        );

        // The pair the supervisor does pass. Each number is given away, as
        // an exec gives it to the child, and `named` owns it from there.
        let (read, _write) = pipe().unwrap();
        let lifeline = read.into_raw_fd().to_string();
        let inherited = Inherited::named(Some(&lifeline), Some(&socket.into_raw_fd().to_string()))
            .expect("a pipe and a socket were refused");
        assert!(inherited.net.is_some());
        let (read, _write) = pipe().unwrap();
        let alone = Inherited::named(Some(&read.into_raw_fd().to_string()), None).unwrap();
        assert!(alone.net.is_none());
    }

    #[test]
    fn the_lifeline_fires_only_after_the_supervisor_is_gone_and_the_grace_has_passed() {
        let (read, write) = pipe().unwrap();
        // The console, with the guest's end kept by the test.
        let (console, mut guest) = pipe().unwrap();
        let mut console = File::from(console);
        let (ended, end) = channel();
        let grace = Duration::from_millis(300);
        watch_lifeline(read, move || {
            drain(&mut console, grace);
            ended.send(Instant::now()).unwrap();
        })
        .unwrap();

        // While the supervisor lives, nothing happens, however long, and
        // nothing is taken from the console, which is the supervisor's.
        guest_write(&mut guest, b"for the supervisor");
        assert!(end.recv_timeout(Duration::from_millis(400)).is_err());

        // The supervisor dies: the kernel closes its end of the pipe. A
        // guest that prints far more than a pipe holds is not held up.
        let died = Instant::now();
        drop(write);
        let printing = thread::spawn(move || {
            let chunk = [b'c'; 64 * 1024];
            for _ in 0..16 {
                guest_write(&mut guest, &chunk);
            }
            Instant::now()
        });
        let at = end
            .recv_timeout(Duration::from_secs(5))
            .expect("the lifeline never fired");
        // Not before the guest had its time to stop by itself.
        assert!(at - died >= grace, "fired after {:?}", at - died);
        let printed = printing.join().unwrap();
        assert!(printed < at, "the guest's console was not kept flowing");
    }

    fn guest_write(guest: &mut OwnedFd, data: &[u8]) {
        let mut file = File::from(guest.try_clone().unwrap());
        file.write_all(data).unwrap();
    }
}
