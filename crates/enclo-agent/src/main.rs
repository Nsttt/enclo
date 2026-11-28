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
//! `guest/build.sh` cross-compiles it for the musl target. The three modules
//! that hold rules and no system calls are compiled, and tested, everywhere.

#[cfg(target_os = "linux")]
mod exec;
mod flow;
#[cfg(target_os = "linux")]
mod guest;
mod mounts;
#[cfg(target_os = "linux")]
mod reaper;
#[cfg(target_os = "linux")]
mod sys;
mod table;

/// What `enclo-agent fs ...` exits with while it has no operation to run.
#[cfg(target_os = "linux")]
const EXIT_USAGE: i32 = 2;

/// The agent started again as a helper for moving files, by `exec::spawn`
/// for an `ExecStart` that names one. It has no operations yet.
#[cfg(target_os = "linux")]
fn fs_helper() -> ! {
    eprintln!("enclo-agent: this build has no fs helper");
    std::process::exit(EXIT_USAGE)
}

fn main() {
    #[cfg(target_os = "linux")]
    {
        // PID 1 is the guest's init whatever its arguments are. Any other
        // process that names `fs` is a helper started by `exec::spawn`.
        let helper = std::env::args_os().nth(1).is_some_and(|arg| arg == "fs");
        if helper && std::process::id() != 1 {
            fs_helper();
        }
        guest::run();
    }

    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("enclo-agent runs as init inside a Linux guest. See guest/build.sh.");
        std::process::exit(1);
    }
}
