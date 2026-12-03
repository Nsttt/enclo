//! Boots enclo's guest from three disk images, with its console in a file,
//! and nothing else: no supervisor, no network. For bringing up the VMM on
//! a new platform.
//!
//!     boot <system.erofs> <root.erofs> <writable.ext4> <console.log> [agent socket]
//!
//! With no agent socket the agent finds nothing to report to and the guest
//! powers off, which is enough to see the kernel and the agent start.

use std::env;
use std::process::ExitCode;

use enclo_vmm::{Console, Disk, Init, LogLevel, RootDisk, VmConfig, VsockPort};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if !(4..=5).contains(&args.len()) {
        eprintln!(
            "usage: boot <system.erofs> <root.erofs> <writable.ext4> <console.log> [agent socket]"
        );
        return ExitCode::from(2);
    }
    let disk = |id: &str, path: &str, read_only| Disk {
        id: id.to_owned(),
        path: path.into(),
        read_only,
    };
    let config = VmConfig {
        vcpus: 2,
        memory_mib: 2048,
        disks: vec![
            disk("system", &args[0], true),
            disk("root", &args[1], true),
            disk("writable", &args[2], false),
        ],
        root: RootDisk {
            device: "/dev/vda".to_owned(),
            fstype: "erofs".to_owned(),
        },
        init: Init {
            path: "/enclo-agent".to_owned(),
            env: Vec::new(),
        },
        net: None,
        vsock_ports: args
            .get(4)
            .map(|socket| VsockPort {
                port: enclo_proto::AGENT_PORT,
                socket_path: socket.into(),
            })
            .into_iter()
            .collect(),
        console: Console::Path(args[3].clone().into()),
        log_level: match env::var("ENCLO_KRUN_LOG").as_deref() {
            Ok("debug") => LogLevel::Debug,
            Ok("info") => LogLevel::Info,
            Ok("trace") => LogLevel::Trace,
            _ => LogLevel::Warn,
        },
    };
    match enclo_vmm::enter(config) {
        Ok(never) => match never {},
        Err(err) => {
            eprintln!("boot: {err}");
            ExitCode::FAILURE
        }
    }
}
