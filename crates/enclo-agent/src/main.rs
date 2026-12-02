//! `enclo-agent` is PID 1 inside the guest. It mounts the workload root, brings
//! up the network, and runs commands for the shim over one vsock connection.
//!
//! One connection carries everything. Commands run side by side, each in its
//! own process group, and can be signalled, fed on stdin and ended one by
//! one. There is no PTY. Nothing here is a security boundary. The guest is
//! untrusted, and that includes this program.
//!
//! The crate builds on every host so `cargo build` works at the workspace
//! root, but it only does anything as a static Linux binary inside a guest.
//! `guest/build.sh` cross-compiles it for the musl target. The modules that
//! hold rules and no system calls are compiled, and tested, everywhere.

#[cfg(target_os = "linux")]
mod exec;
mod flow;
#[cfg(target_os = "linux")]
mod fs;
#[cfg(target_os = "linux")]
mod guest;
mod mounts;
#[cfg(target_os = "linux")]
mod reaper;
#[cfg(target_os = "linux")]
mod sys;
mod table;
// Its callers are Linux only. Its rules are tested everywhere.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod user;

fn main() {
    #[cfg(target_os = "linux")]
    {
        // PID 1 is the guest's init whatever its arguments are. Any other
        // process that names `fs` is a helper started by `exec::spawn`.
        let helper = std::env::args_os().nth(1).is_some_and(|arg| arg == "fs");
        if helper && std::process::id() != 1 {
            let args: Vec<std::ffi::OsString> = std::env::args_os().skip(2).collect();
            fs::helper(&args);
        }
        guest::run();
    }

    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("enclo-agent runs as init inside a Linux guest. See guest/build.sh.");
        std::process::exit(1);
    }
}
