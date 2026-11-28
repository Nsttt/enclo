//! The `vm` subcommand: the process that becomes one sandbox's VM.

use std::convert::Infallible;
use std::env;
use std::fs;
use std::io::Write;
use std::net::SocketAddrV4;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use enclo_net::{Egress, StackConfig, StatsSnapshot};
use enclo_proto::{AGENT_PORT, Bye};
use enclo_vmm::{Disk, Init, LogLevel, NetDevice, RootDisk, VmConfig, VsockPort};
use serde_json::json;

use crate::console::{self, Capture};
use crate::session::{self, ExecResult, Outcome, Session};
use crate::spec::{EgressSpec, Spec};
use crate::{AGENT_SOCKET, CONSOLE_LOG, CONSOLE_PIPE, EXIT_FAILED, REPORT, print_console_tail};

/// Locally administered addresses. Nothing outside this process sees them.
const GATEWAY_MAC: [u8; 6] = [0x02, 0x45, 0x4e, 0x43, 0x4c, 0x01];
const GUEST_MAC: [u8; 6] = [0x02, 0x45, 0x4e, 0x43, 0x4c, 0x02];

const DNS_PORT: u16 = 53;

/// How long the agent gets to sync and unmount before the shim gives up,
/// on top of the grace it gives the guest's processes.
const POWEROFF_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the guest's processes get between SIGTERM and SIGKILL when a
/// run ends. A run that ended normally has left at most background
/// processes, and most of them go at once.
const POWEROFF_GRACE_MS: u32 = 5000;
/// How long libkrun gets to end the process once the guest was told to stop.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_GUEST_DID_NOT_STOP: i32 = 70;

/// Set just before the VM is entered, read by the session thread.
static VM_ENTER: OnceLock<Instant> = OnceLock::new();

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

/// Boots the VM described by the spec. Returns only on failure.
pub fn run(start: Instant, spec_path: &Path) -> Result<Infallible> {
    let spec = Spec::load(spec_path)?;

    fs::create_dir_all(&spec.run_dir)
        .with_context(|| format!("creating {}", spec.run_dir.display()))?;
    // Everything in the run directory is addressed by a relative name from
    // here on. That keeps the agent socket's path short: Unix socket paths
    // are limited to about a hundred bytes, and a run directory can be deep.
    env::set_current_dir(&spec.run_dir)
        .with_context(|| format!("entering {}", spec.run_dir.display()))?;

    // The agent dials out as soon as it starts, so the socket has to be
    // listening before the guest boots.
    match fs::remove_file(AGENT_SOCKET) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("removing a stale agent socket"),
    }
    let listener = UnixListener::bind(AGENT_SOCKET).context("binding the agent socket")?;

    // A wrong path fails here, with no guest booted and no disk mounted.
    session::check_output_files(&spec)?;
    // libkrun writes the console to the pipe, and the capture keeps the end
    // of it in the log. See `console.rs` for why it is not a plain file.
    let capture = console::capture(Path::new(CONSOLE_PIPE), Path::new(CONSOLE_LOG))
        .context("setting up the guest console")?;

    let mut net_device = None;
    let mut stack = None;
    if let Some(net) = &spec.network {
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
        stack = Some(enclo_net::spawn(config, stack_end).context("starting the network stack")?);
        net_device = Some(NetDevice {
            socket: vmm_end,
            mac: GUEST_MAC,
        });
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
        net: net_device,
        vsock_ports: vec![VsockPort {
            port: AGENT_PORT,
            socket_path: AGENT_SOCKET.into(),
        }],
        console_log: CONSOLE_PIPE.into(),
        log_level: log_level(),
    };

    let spec_path = spec_path.to_owned();
    thread::Builder::new()
        .name("agent-session".to_owned())
        .spawn(move || {
            drive(
                start,
                &listener,
                &spec,
                &spec_path,
                stack.as_ref(),
                &capture,
            )
        })
        .context("starting the session thread")?;

    VM_ENTER.get_or_init(Instant::now);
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

/// Runs the session to completion on its own thread. It never returns: every
/// path ends the process, because the main thread belongs to libkrun.
fn drive(
    start: Instant,
    listener: &UnixListener,
    spec: &Spec,
    spec_path: &Path,
    stack: Option<&enclo_net::Handle>,
    console: &Capture,
) -> ! {
    match session(start, listener, spec, spec_path, stack) {
        Ok(true) => {
            // The agent stops the guest when it sees the connection close,
            // and libkrun then ends this process with status 0. If that does
            // not happen, say so instead of hanging.
            thread::sleep(STOP_TIMEOUT);
            eprintln!(
                "enclo-shim: the guest did not stop within {}s of poweroff",
                STOP_TIMEOUT.as_secs()
            );
            std::process::exit(EXIT_GUEST_DID_NOT_STOP);
        }
        Ok(false) => std::process::exit(i32::from(EXIT_FAILED)),
        Err(err) => {
            eprintln!("enclo-shim: {err:#}");
            console.settle();
            print_console_tail(Path::new(CONSOLE_LOG));
            std::process::exit(i32::from(EXIT_FAILED));
        }
    }
}

/// Returns whether every command exited with status zero.
///
/// Every run ends with a power-off, a run that timed out included: the
/// command was ended in the guest, so the agent is free to unmount. By the
/// time this returns the report is written, and after a clean power-off the
/// session is closed.
fn session(
    start: Instant,
    listener: &UnixListener,
    spec: &Spec,
    spec_path: &Path,
    stack: Option<&enclo_net::Handle>,
) -> Result<bool> {
    let mut session = Session::establish(listener, spec)?;

    let mut results = Vec::new();
    let mut timed_out = false;
    let mut pending = spec.exec.iter().enumerate();
    for (index, exec) in pending.by_ref() {
        // Stream zero is control, so execs count from one.
        let result = session.exec(index as u32 + 1, exec, spec.output_limit_bytes)?;
        match (result.outcome, result.code) {
            (Outcome::TimedOut, _) => eprintln!(
                "enclo-shim: {:?} timed out after {}s",
                result.argv, exec.timeout_secs
            ),
            (Outcome::Signaled, _) => eprintln!(
                "enclo-shim: {:?} was killed by signal {}",
                result.argv, result.signal
            ),
            (_, Some(code)) if code != 0 => {
                eprintln!("enclo-shim: {:?} exited with status {code}", result.argv);
            }
            _ => {}
        }
        timed_out = result.outcome == Outcome::TimedOut;
        let stop = timed_out || (spec.stop_on_failure && !result.succeeded());
        results.push(result);
        if stop {
            break;
        }
    }
    // Whatever is left was never started. Each still gets its entry, so the
    // report has one per command of the spec, in the spec's order.
    results.extend(pending.map(|(_, exec)| ExecResult::not_run(exec)));
    let all_ok = results.iter().all(ExecResult::succeeded);
    let net = stack.map(|s| s.stats());

    let patience = POWEROFF_TIMEOUT + Duration::from_millis(u64::from(POWEROFF_GRACE_MS));
    let shutdown = match session.poweroff(POWEROFF_GRACE_MS, patience) {
        Ok(bye) => {
            if !bye.detail.is_empty() {
                eprintln!(
                    "enclo-shim: the guest reported while shutting down: {}",
                    session::printable(&bye.detail)
                );
            }
            shutdown_name(&bye)
        }
        // A command that would not end, an agent that stopped answering,
        // or one that took only part of a frame before the command's time
        // was up, which the session refuses to send anything after. The
        // commands' own results are known and are worth more than this
        // failure, so the report is written before the caller ends the
        // process, and with it the VM, disk mounted.
        Err(err) if timed_out => {
            eprintln!("enclo-shim: {err:#}");
            "killed"
        }
        Err(err) => return Err(err),
    };
    let run = Run {
        start,
        spec_path,
        session: &session,
    };
    publish(&report(&run, &results, net, all_ok, shutdown))?;

    // Dropping the session closes the connection, which is the agent's cue
    // to stop the guest.
    drop(session);
    Ok(all_ok)
}

/// The word the report has for how the guest's disk was left.
fn shutdown_name(bye: &Bye) -> &'static str {
    if bye.clean { "clean" } else { "unclean" }
}

/// Writes the report whole or not at all, since the supervisor reads it as
/// the verdict: a temporary file first, then a rename over the real name.
fn publish(report: &serde_json::Value) -> Result<()> {
    let partial = format!("{REPORT}.tmp");
    fs::write(&partial, format!("{report:#}\n")).context("writing the report")?;
    fs::rename(&partial, REPORT).context("publishing the report")?;
    summarize(report);
    std::io::stdout().flush().ok();
    Ok(())
}

fn millis(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 1e5).round() / 100.0
}

/// What a report says about the run as a whole.
struct Run<'a> {
    start: Instant,
    spec_path: &'a Path,
    session: &'a Session,
}

fn report(
    run: &Run,
    results: &[ExecResult],
    net: Option<StatsSnapshot>,
    all_ok: bool,
    shutdown: &str,
) -> serde_json::Value {
    let (start, session) = (run.start, run.session);
    let vm_enter = *VM_ENTER.get().unwrap_or(&start);
    let marks = &session.marks;
    let (hello, ready) = (&session.hello, &session.ready);
    let guest_ms = |from: u64, to: u64| millis(Duration::from_nanos(to.saturating_sub(from)));

    json!({
        "result": if all_ok { "ok" } else { "failed" },
        // The spec this run was started with, as it was named on the command
        // line. A run directory is reused, and this is how a reader tells
        // that a report belongs to the run it is asking about.
        "spec": run.spec_path,
        // "clean" when the agent unmounted the writable disk, "unclean"
        // when it said it could not, and "killed" when it never answered
        // and the VM was ended as it was.
        "shutdown": shutdown,
        "boot_ms": {
            // Host clock, from the first line of this process's main.
            "shim_start_to_vm_enter": millis(vm_enter - start),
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

fn summarize(report: &serde_json::Value) {
    let boot = &report["boot_ms"];
    eprintln!(
        "enclo-shim: {} ms to hello, {} ms to ready, guest kernel to agent {} ms, result {}",
        boot["shim_start_to_hello"],
        boot["shim_start_to_ready"],
        boot["guest_kernel_to_agent_main"],
        report["result"].as_str().unwrap_or("?"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_says_unclean_when_the_agent_could_not_unmount() {
        let clean = Bye {
            clean: true,
            detail: String::new(),
        };
        assert_eq!(shutdown_name(&clean), "clean");
        // Made read-only is clean too, and the agent says so in `clean`.
        let unclean = Bye {
            clean: false,
            detail: "umount /run/enclo/rw: Device or resource busy".to_owned(),
        };
        assert_eq!(shutdown_name(&unclean), "unclean");
        // A bye from an agent of 0.1.0 has no fields. It cannot be taken
        // for a clean one, though this shim never gets that far with it.
        assert_eq!(shutdown_name(&Bye::default()), "unclean");
    }
}
